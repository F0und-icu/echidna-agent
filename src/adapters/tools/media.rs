//! Fixed, explicitly configured media Tools using the existing Artifact owner.

use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{AUTHORIZATION, HeaderMap};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::adapters::artifact_store::LocalArtifactStore;
use crate::adapters::credentials::{
    CHATGPT_ACCOUNT_ID, CredentialResolution, CredentialSource, bearer_header,
};
use crate::adapters::image::{LOCAL_IMAGE_INPUT_LIMITS, inspect_image_artifact};
use crate::adapters::media::audio_format;
use crate::adapters::media::{ImageOptions, MediaError, MediaHttpClient, MediaInput};
use crate::domain::artifacts::{ArtifactId, ArtifactScope};
use crate::domain::events::StreamId;
use crate::domain::tools::{
    ResourceKey, ToolDeterminism, ToolEffect, ToolExecutionOutcome, ToolExecutionPlan,
    ToolExposure, ToolParallelism, ToolRetryPolicy, ToolSpec,
};
use crate::ports::artifact::ArtifactStore;
use crate::ports::tool::{ToolExecutionError, ToolExecutorError};

use super::artifact::{
    ArtifactStoreArgs, preflight_artifact, publish_artifact, read_artifact_bytes_bounded,
};
use super::resources::ResourceKeyResolver;
use super::{ToolRegistry, decode_arguments, invalid_arguments};

const AUDIO_INPUT_LIMIT: usize = 25 * 1024 * 1024;
const CODEX_EDIT_IMAGES: usize = 5;
const CODEX_QUALITY: [&str; 4] = ["auto", "low", "medium", "high"];
const CODEX_BACKGROUND: [&str; 3] = ["auto", "opaque", "transparent"];

#[derive(Clone)]
pub(crate) enum MediaCredential {
    Inline(String),
    Reference(String),
    CodexSubscription(String),
}

#[derive(Clone)]
pub(crate) struct MediaBinding {
    base_url: String,
    model: String,
    credential: MediaCredential,
    credential_source: Arc<dyn CredentialSource>,
    connect_timeout: Duration,
    read_timeout: Duration,
}

impl MediaBinding {
    pub(crate) const CODEX_IMAGE_MODEL: &'static str = "gpt-image-2";

    pub(crate) fn new(
        base_url: String,
        model: String,
        credential: MediaCredential,
        credential_source: Arc<dyn CredentialSource>,
        connect_timeout: Duration,
        read_timeout: Duration,
    ) -> Self {
        Self {
            base_url,
            model,
            credential,
            credential_source,
            connect_timeout,
            read_timeout,
        }
    }

    fn codex(&self) -> bool {
        matches!(self.credential, MediaCredential::CodexSubscription(_))
    }

    async fn client(&self) -> Result<MediaHttpClient, String> {
        let mut headers = HeaderMap::new();
        let authorization = match &self.credential {
            MediaCredential::Inline(key) => bearer_header(key, "media"),
            MediaCredential::Reference(reference) => {
                let key = self
                    .credential_source
                    .read(reference)
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| format!("credential reference {reference} is not set"))?;
                bearer_header(&key, reference)
            }
            MediaCredential::CodexSubscription(reference) => {
                let CredentialResolution::PendingAccountBound(pending) =
                    self.credential_source.resolve(reference)
                else {
                    return Err("Codex Images requires an account-bound credential".into());
                };
                let (authorization, account) = pending
                    .await
                    .map_err(|error| error.to_string())?
                    .into_headers(reference)
                    .map_err(|error| error.to_string())?;
                headers.insert(CHATGPT_ACCOUNT_ID, account);
                Ok(authorization)
            }
        }
        .map_err(|error| error.to_string())?;
        headers.insert(AUTHORIZATION, authorization);
        Ok(MediaHttpClient::new(
            self.base_url.clone(),
            headers,
            self.connect_timeout,
            self.read_timeout,
        ))
    }
}

#[derive(Clone, Default)]
pub(crate) struct MediaBindings {
    pub generate_image: Option<MediaBinding>,
    pub edit_image: Option<MediaBinding>,
    pub generate_speech: Option<MediaBinding>,
    pub transcribe_audio: Option<MediaBinding>,
}

pub(crate) type MediaObserver =
    Arc<dyn Fn(MediaOperationEvent) -> Result<(), String> + Send + Sync>;

#[derive(Serialize)]
pub(crate) struct MediaOperationEvent {
    pub session_id: String,
    pub call_id: String,
    pub operation: String,
    pub phase: MediaOperationPhase,
    pub details: Value,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MediaOperationPhase {
    Started,
    Completed,
    Failed,
    Unknown,
}

struct OperationGuard {
    observer: Option<MediaObserver>,
    session_id: String,
    call_id: String,
    operation: String,
    request: Value,
    settled: bool,
}

impl OperationGuard {
    fn start(
        observer: Option<MediaObserver>,
        session_id: &StreamId,
        plan: &ToolExecutionPlan,
        operation: &str,
        endpoint: String,
        model: &str,
        request: Value,
    ) -> Result<Self, String> {
        let capture =
            json!({"operation":operation,"endpoint":endpoint,"model":model,"request":request});
        let guard = Self {
            observer,
            session_id: session_id.as_str().to_owned(),
            call_id: plan.call.call_id.as_str().to_owned(),
            operation: operation.to_owned(),
            request: capture,
            settled: false,
        };
        if let Err(error) = guard.emit(MediaOperationPhase::Started, guard.request.clone()) {
            let mut guard = guard;
            guard.settled = true;
            return Err(error);
        }
        Ok(guard)
    }
    fn emit(&self, phase: MediaOperationPhase, details: Value) -> Result<(), String> {
        if let Some(observer) = &self.observer {
            observer(MediaOperationEvent {
                session_id: self.session_id.clone(),
                call_id: self.call_id.clone(),
                operation: self.operation.clone(),
                phase,
                details,
            })?;
        }
        Ok(())
    }
    fn finish(&mut self, phase: MediaOperationPhase, details: Value) -> Option<String> {
        self.settled = true;
        self.emit(phase, details).err()
    }
}

impl Drop for OperationGuard {
    fn drop(&mut self) {
        if !self.settled {
            let _ = self.emit(
                MediaOperationPhase::Unknown,
                json!({"error":"media operation ended before a terminal response was observed"}),
            );
        }
    }
}

impl MediaBindings {
    pub(super) fn get(&self, tool: Tool) -> Option<&MediaBinding> {
        match tool {
            Tool::GenerateImage => self.generate_image.as_ref(),
            Tool::EditImage => self.edit_image.as_ref(),
            Tool::GenerateSpeech => self.generate_speech.as_ref(),
            Tool::TranscribeAudio => self.transcribe_audio.as_ref(),
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Tool {
    GenerateImage,
    EditImage,
    GenerateSpeech,
    TranscribeAudio,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImageArgs {
    prompt: String,
    #[serde(default)]
    images: Option<Vec<String>>,
    #[serde(default)]
    n: Option<u32>,
    #[serde(default)]
    size: Option<String>,
    #[serde(default)]
    quality: Option<String>,
    #[serde(default)]
    background: Option<String>,
    #[serde(default)]
    output_format: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeechArgs {
    input: String,
    voice: String,
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    instructions: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TranscribeArgs {
    audio: String,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    prompt: Option<String>,
}

impl Tool {
    pub(super) const ALL: [Self; 4] = [
        Self::GenerateImage,
        Self::EditImage,
        Self::GenerateSpeech,
        Self::TranscribeAudio,
    ];

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::GenerateImage => "generate_image",
            Self::EditImage => "edit_image",
            Self::GenerateSpeech => "generate_speech",
            Self::TranscribeAudio => "transcribe_audio",
        }
    }

    fn codex(self, registry: &ToolRegistry) -> bool {
        registry
            .media_bindings
            .read()
            .expect("media bindings lock poisoned")
            .as_ref()
            .and_then(|bindings| bindings.get(self))
            .expect("registered media Tool has a binding")
            .codex()
    }

    pub(super) fn spec(self, registry: &ToolRegistry) -> ToolSpec {
        let codex = self.codex(registry);
        let mut image_properties = json!({"prompt":{"type":"string","minLength":1},"images":{"type":"array","items":{"type":"string","minLength":1},"minItems":1,"maxItems":16},"n":{"type":"integer","minimum":1,"maximum":10},"size":{"type":"string"},"quality":{"type":"string"},"background":{"type":"string"},"output_format":{"type":"string","enum":["png","jpeg"]}});
        if codex {
            image_properties["images"]["maxItems"] = json!(CODEX_EDIT_IMAGES);
            image_properties["n"]["maximum"] = json!(1);
            image_properties["output_format"]["enum"] = json!(["png"]);
            image_properties["quality"]["enum"] = json!(CODEX_QUALITY);
            image_properties["background"]["enum"] = json!(CODEX_BACKGROUND);
        }
        let (properties, required, usage) = match self {
            Self::GenerateImage => {
                let mut p = image_properties;
                p.as_object_mut().unwrap().remove("images");
                (p, json!(["prompt"]), "generate a new image")
            }
            Self::EditImage => (
                image_properties,
                json!(["prompt", "images"]),
                "edit one or more existing image Artifacts",
            ),
            Self::GenerateSpeech => (
                json!({"input":{"type":"string","minLength":1},"voice":{"type":"string","minLength":1},"format":{"type":"string","enum":["mp3","opus","aac","flac","wav"]},"instructions":{"type":"string"}}),
                json!(["input", "voice"]),
                "synthesize speech audio from text",
            ),
            Self::TranscribeAudio => (
                json!({"audio":{"type":"string","minLength":1},"language":{"type":"string"},"prompt":{"type":"string"}}),
                json!(["audio"]),
                "transcribe an existing audio Artifact",
            ),
        };
        let file = json!({"type":"object","properties":{"field":{"type":"string"},"artifact_id":{"type":"string"},"filename":{"type":"string"},"content_type":{"type":"string"}},"required":["field","artifact_id","filename","content_type"],"additionalProperties":false});
        let (mut request_schema, response_schema) = match self {
            Self::GenerateImage | Self::EditImage => (
                json!({"type":"object","properties":{"model":{"type":"string"},"prompt":{"type":"string"},"n":{"type":"integer"},"size":{"type":"string"},"quality":{"type":"string"},"background":{"type":"string"},"output_format":{"type":"string"},"image_files":{"type":"array","items":file}},"required":["model","prompt","n","output_format"],"additionalProperties":false}),
                json!({"type":"object","properties":{"data":{"type":"array","items":{"type":"object"}},"usage":{"type":"object"},"output_format":{"type":"string"}}}),
            ),
            Self::GenerateSpeech => (
                json!({"type":"object","properties":{"model":{"type":"string"},"input":{"type":"string"},"voice":{"type":"string"},"response_format":{"type":"string"},"instructions":{"type":"string"}},"required":["model","input","voice","response_format"],"additionalProperties":false}),
                json!({"type":"object","properties":{"content_type":{"type":["string","null"]},"body_bytes":{"type":"integer"}},"required":["content_type","body_bytes"],"additionalProperties":false}),
            ),
            Self::TranscribeAudio => (
                json!({"type":"object","properties":{"model":{"type":"string"},"file":file,"language":{"type":"string"},"prompt":{"type":"string"}},"required":["model","file"],"additionalProperties":false}),
                json!({"type":"object","properties":{"text":{"type":"string"},"usage":{"type":"object"}},"required":["text"]}),
            ),
        };
        if codex {
            request_schema["required"] =
                json!(["model", "prompt", "size", "quality", "background"]);
        }
        let captured_request = json!({"type":"object","properties":{"operation":{"type":"string"},"endpoint":{"type":"string"},"model":{"type":"string"},"request":request_schema},"required":["operation","endpoint","model","request"],"additionalProperties":false});
        let mut output = json!({"type":"object","properties":{"request":captured_request,"response":response_schema,"status":{"type":"integer"},"request_id":{"type":["string","null"]},"observation_error":{"type":["string","null"]}},"required":["request","response","status","request_id","observation_error"],"additionalProperties":false});
        if self == Self::TranscribeAudio {
            output["properties"]["text"] = json!({"type":"string"});
            output["required"]
                .as_array_mut()
                .unwrap()
                .push(json!("text"));
        } else {
            output["properties"]["media"] = json!({"type":"array","items":{"type":"object","properties":{"artifact_id":{"type":"string"},"media_type":{"type":"string"},"size_bytes":{"type":"integer"},"blob_id":{"type":"string"},"name":{"type":"string"}},"required":["artifact_id","media_type","size_bytes","blob_id","name"],"additionalProperties":false}});
            output["required"]
                .as_array_mut()
                .unwrap()
                .push(json!("media"));
        }
        super::spec(
            self.name(),
            "native-media-v1",
            super::description(
                usage,
                "the configured operation does not match the requested task.",
                "existing Artifacts for input and explicit operation parameters.",
                "actual Provider results and durable media references.",
                false,
            ),
            ToolExposure::Direct,
            json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}),
            output,
            ToolParallelism::ResourceLocked,
            Some("file:.echidna/research.jsonl"),
            ToolEffect::ExternalMutation,
            ToolRetryPolicy::NeverAutoRetry,
            ToolDeterminism::Nondeterministic,
            600_000,
        )
    }

    pub(super) fn normalize(
        self,
        registry: &ToolRegistry,
        value: Value,
    ) -> Result<(Value, Vec<ResourceKey>), ToolExecutorError> {
        match self {
            Self::GenerateImage | Self::EditImage => {
                let args: ImageArgs = decode_arguments(self.name(), value.clone())?;
                if args.prompt.trim().is_empty() {
                    return Err(invalid_arguments(self.name(), "prompt must not be empty"));
                }
                let codex = self.codex(registry);
                let max_images = if codex { CODEX_EDIT_IMAGES } else { 16 };
                match (self, &args.images) {
                    (Self::GenerateImage, None) => (),
                    (Self::EditImage, Some(images))
                        if !images.is_empty()
                            && images.len() <= max_images
                            && images.iter().all(|id| !id.trim().is_empty()) => {}
                    _ => {
                        return Err(invalid_arguments(
                            self.name(),
                            format!(
                                "edit requires 1 to {max_images} image Artifact IDs; generation accepts none"
                            ),
                        ));
                    }
                }
                let format = args.output_format.as_deref().unwrap_or("png");
                if codex {
                    if args.n.unwrap_or(1) != 1 || format != "png" {
                        return Err(invalid_arguments(
                            self.name(),
                            "Codex Images returns one PNG per call",
                        ));
                    }
                    if args
                        .quality
                        .as_deref()
                        .is_some_and(|q| !CODEX_QUALITY.contains(&q))
                        || args
                            .background
                            .as_deref()
                            .is_some_and(|b| !CODEX_BACKGROUND.contains(&b))
                    {
                        return Err(invalid_arguments(
                            self.name(),
                            "unsupported Codex image quality or background",
                        ));
                    }
                } else {
                    if args.n.is_some_and(|n| !(1..=10).contains(&n)) {
                        return Err(invalid_arguments(self.name(), "n must be between 1 and 10"));
                    }
                    image_media_type(format).ok_or_else(|| {
                        invalid_arguments(self.name(), "unsupported image output_format")
                    })?;
                }
            }
            Self::GenerateSpeech => {
                let args: SpeechArgs = decode_arguments(self.name(), value.clone())?;
                if args.input.trim().is_empty() || args.voice.trim().is_empty() {
                    return Err(invalid_arguments(
                        self.name(),
                        "input and voice must not be empty",
                    ));
                }
                audio_media_type(args.format.as_deref().unwrap_or("mp3"))
                    .ok_or_else(|| invalid_arguments(self.name(), "unsupported audio format"))?;
            }
            Self::TranscribeAudio => {
                let args: TranscribeArgs = decode_arguments(self.name(), value.clone())?;
                if args.audio.trim().is_empty() {
                    return Err(invalid_arguments(
                        self.name(),
                        "audio Artifact ID must not be empty",
                    ));
                }
            }
        }
        Ok((
            value,
            vec![
                ResourceKeyResolver::new(&registry.project_root)
                    .project_file(registry.control_directory_name, "research.jsonl"),
            ],
        ))
    }
}

fn image_media_type(format: &str) -> Option<&'static str> {
    match format {
        "png" => Some("image/png"),
        "jpeg" => Some("image/jpeg"),
        _ => None,
    }
}
fn audio_media_type(format: &str) -> Option<&'static str> {
    match format {
        "mp3" | "opus" | "aac" | "flac" | "wav" => audio_format::media_type(format),
        _ => None,
    }
}

fn validate_audio(bytes: &[u8], format: &str) -> Result<(), String> {
    if audio_format::matches(format, bytes) {
        Ok(())
    } else {
        Err(format!("invalid {format} audio returned by provider"))
    }
}

fn remove_null_fields(value: &mut Value) {
    value
        .as_object_mut()
        .expect("fixed request object")
        .retain(|_, value| !value.is_null());
}

impl Tool {
    pub(super) async fn execute(
        self,
        registry: &ToolRegistry,
        plan: ToolExecutionPlan,
    ) -> Result<ToolExecutionOutcome, ToolExecutionError> {
        let binding = registry
            .media_bindings
            .read()
            .expect("media bindings lock poisoned")
            .as_ref()
            .and_then(|bindings| bindings.get(self))
            .expect("registered media Tool has a binding")
            .clone();
        let client = match binding.client().await {
            Ok(client) => client,
            Err(message) => return Ok(failed(plan, "media_credential_unavailable", message)),
        };
        let session_id = registry
            .media_session_id
            .as_ref()
            .expect("media Tools have a Session");
        let occurred_at = match super::operation_time::current_utc() {
            Ok(time) => time,
            Err(message) => return Ok(failed(plan, "media_clock_unavailable", message)),
        };

        match self {
            Self::GenerateImage | Self::EditImage => {
                let args: ImageArgs = decode_arguments(self.name(), plan.call.arguments.clone())
                    .expect("normalized media arguments");
                let format = args.output_format.as_deref().unwrap_or("png");
                let media_type = image_media_type(format).expect("normalized image format");
                let parent_ids = args.images.clone().unwrap_or_default();
                let codex = binding.codex();
                let mut inputs = Vec::new();
                for id in &parent_ids {
                    let input = match read_input(
                        registry,
                        id,
                        LOCAL_IMAGE_INPUT_LIMITS.max_input_bytes as usize,
                    ) {
                        Ok(input) => input,
                        Err(message) => return Ok(failed(plan, "media_input_invalid", message)),
                    };
                    if codex {
                        if let Err(error) = inspect_image_artifact(&input.bytes, &input.mime) {
                            return Ok(failed(
                                plan,
                                "media_input_invalid",
                                format!("Artifact {id}: {error}"),
                            ));
                        }
                    } else if !input.mime.starts_with("image/") {
                        return Ok(failed(
                            plan,
                            "media_input_invalid",
                            format!("Artifact {id} is not an image"),
                        ));
                    }
                    inputs.push(input);
                }
                let count = args.n.unwrap_or(1);
                let mut publications = Vec::new();
                for index in 0..count {
                    let publication = artifact_arguments(
                        session_id,
                        &plan,
                        &occurred_at,
                        index,
                        media_type,
                        &parent_ids,
                        (self.name(), format),
                    );
                    if let Err(error) =
                        preflight_artifact(&registry.project_root, &plan, &publication)
                    {
                        return Ok(failed(plan, error.code, error.message));
                    }
                    publications.push(publication);
                }
                let mut request = if codex {
                    json!({"model":binding.model, "prompt":args.prompt, "size":args.size.as_deref().unwrap_or("auto"),
                        "quality":args.quality.as_deref().unwrap_or("auto"), "background":args.background.as_deref().unwrap_or("opaque")})
                } else {
                    json!({"model":binding.model, "prompt":args.prompt, "n":count, "size":args.size, "quality":args.quality, "background":args.background, "output_format":format})
                };
                remove_null_fields(&mut request);
                let mut capture = request.clone();
                if self == Self::EditImage {
                    let field = if codex { "images" } else { "image[]" };
                    capture["image_files"] = Value::Array(parent_ids.iter().zip(&inputs).map(|(artifact_id, input)| json!({"field":field,"artifact_id":artifact_id,"filename":input.name,"content_type":input.mime})).collect());
                }
                let mut parts = Vec::new();
                if !codex {
                    for input in inputs.drain(..) {
                        match input.into_part() {
                            Ok(part) => parts.push(part),
                            Err(error) => return Ok(failed(plan, "media_input_invalid", error)),
                        }
                    }
                }
                let endpoint = if self == Self::EditImage {
                    "images/edits"
                } else {
                    "images/generations"
                };
                let mut observation = match OperationGuard::start(
                    registry.media_observer.clone(),
                    session_id,
                    &plan,
                    self.name(),
                    format!("{}/{endpoint}", binding.base_url.trim_end_matches('/')),
                    &binding.model,
                    capture,
                ) {
                    Ok(observation) => observation,
                    Err(error) => return Ok(failed(plan, "media_observer_failed", error)),
                };
                let response = if self == Self::EditImage && !codex {
                    let options = ImageOptions {
                        n: Some(count),
                        size: args.size,
                        quality: args.quality,
                        background: args.background,
                        output_format: Some(format.to_owned()),
                    };
                    client
                        .edit_image(&binding.model, &args.prompt, parts, options)
                        .await
                } else {
                    client.json_image(request, inputs).await
                };
                let response = match response {
                    Ok(response) => response,
                    Err(error) => return media_error(plan, error, &mut observation),
                };
                if response.images.len() != publications.len() {
                    return Ok(invalid_response(
                        plan,
                        format!(
                            "provider returned {} images for requested count {count}",
                            response.images.len()
                        ),
                        &mut observation,
                        &response.metadata,
                        response.status,
                        response.request_id.as_deref(),
                    ));
                }
                if let Some(actual) = response
                    .metadata
                    .get("output_format")
                    .and_then(Value::as_str)
                    && actual != format
                {
                    return Ok(invalid_response(
                        plan,
                        format!("provider returned output format {actual}, requested {format}"),
                        &mut observation,
                        &response.metadata,
                        response.status,
                        response.request_id.as_deref(),
                    ));
                }
                for bytes in &response.images {
                    if let Err(error) =
                        crate::adapters::image::validate_generated_image(bytes, media_type)
                    {
                        return Ok(invalid_response(
                            plan,
                            error,
                            &mut observation,
                            &response.metadata,
                            response.status,
                            response.request_id.as_deref(),
                        ));
                    }
                }
                let observation_error = observation.finish(
                    MediaOperationPhase::Completed,
                    json!({"status":response.status,"request_id":response.request_id,"response":response.metadata}),
                );
                let mut refs = Vec::new();
                let mut ids = Vec::new();
                for (index, (bytes, arguments)) in
                    response.images.iter().zip(&publications).enumerate()
                {
                    let published =
                        publish_artifact(&registry.project_root, &plan, arguments, |project| {
                            LocalArtifactStore::for_project(project).publish_bytes(bytes)
                        })
                        .map_err(|error| {
                            ToolExecutionError::OutcomeUnknown {
                                safe_reason: publication_failure(
                                    &error.message,
                                    observation_error.as_deref(),
                                ),
                            }
                        })?;
                    ids.push(published.record.id.clone());
                    refs.push(json!({"artifact_id":published.record.id,"media_type":published.record.media_type,"size_bytes":published.record.size_bytes,"blob_id":published.record.blob_id,"name":format!("image-{}.{}", index + 1, format)}));
                }
                Ok(ToolExecutionOutcome::succeeded_with_artifacts(
                    plan,
                    json!({"media":refs,"request":observation.request,"response":response.metadata,"status":response.status,"request_id":response.request_id,"observation_error":observation_error}),
                    ids,
                ))
            }
            Self::GenerateSpeech => {
                let args: SpeechArgs = decode_arguments(self.name(), plan.call.arguments.clone())
                    .expect("normalized media arguments");
                let format = args.format.as_deref().unwrap_or("mp3");
                let media_type = audio_media_type(format).expect("normalized audio format");
                let publication = artifact_arguments(
                    session_id,
                    &plan,
                    &occurred_at,
                    0,
                    media_type,
                    &[],
                    (self.name(), format),
                );
                if let Err(error) = preflight_artifact(&registry.project_root, &plan, &publication)
                {
                    return Ok(failed(plan, error.code, error.message));
                }
                let mut request = json!({"model":binding.model, "input":args.input, "voice":args.voice, "response_format":format, "instructions":args.instructions});
                remove_null_fields(&mut request);
                let mut observation = match OperationGuard::start(
                    registry.media_observer.clone(),
                    session_id,
                    &plan,
                    self.name(),
                    format!("{}/audio/speech", binding.base_url.trim_end_matches('/')),
                    &binding.model,
                    request.clone(),
                ) {
                    Ok(observation) => observation,
                    Err(error) => return Ok(failed(plan, "media_observer_failed", error)),
                };
                let response = match client
                    .speech(
                        &binding.model,
                        &args.input,
                        &args.voice,
                        format,
                        args.instructions.as_deref(),
                    )
                    .await
                {
                    Ok(response) => response,
                    Err(error) => return media_error(plan, error, &mut observation),
                };
                let response_metadata =
                    json!({"content_type":response.content_type,"body_bytes":response.bytes.len()});
                if let Err(error) = validate_audio(&response.bytes, format) {
                    return Ok(invalid_response(
                        plan,
                        error,
                        &mut observation,
                        &response_metadata,
                        response.status,
                        response.request_id.as_deref(),
                    ));
                }
                let observation_error = observation.finish(
                    MediaOperationPhase::Completed,
                    json!({"status":response.status,"request_id":response.request_id,"response":response_metadata}),
                );
                let published =
                    publish_artifact(&registry.project_root, &plan, &publication, |project| {
                        LocalArtifactStore::for_project(project).publish_bytes(&response.bytes)
                    })
                    .map_err(|error| ToolExecutionError::OutcomeUnknown {
                        safe_reason: publication_failure(
                            &error.message,
                            observation_error.as_deref(),
                        ),
                    })?;
                let media = json!({"artifact_id":published.record.id,"media_type":published.record.media_type,"size_bytes":published.record.size_bytes,"blob_id":published.record.blob_id,"name":format!("speech.{format}")});
                let id = published.record.id;
                Ok(ToolExecutionOutcome::succeeded_with_artifacts(
                    plan,
                    json!({"media":[media],"request":observation.request,"response":response_metadata,"status":response.status,"request_id":response.request_id,"observation_error":observation_error}),
                    vec![id],
                ))
            }
            Self::TranscribeAudio => {
                let args: TranscribeArgs =
                    decode_arguments(self.name(), plan.call.arguments.clone())
                        .expect("normalized media arguments");
                let input = match read_input(registry, &args.audio, AUDIO_INPUT_LIMIT) {
                    Ok(input) if input.mime.starts_with("audio/") || input.mime == "video/mp4" => {
                        input
                    }
                    Ok(_) => {
                        return Ok(failed(plan, "media_input_invalid", "Artifact is not audio"));
                    }
                    Err(message) => return Ok(failed(plan, "media_input_invalid", message)),
                };
                let mut request = json!({"model":binding.model, "file":{"field":"file","artifact_id":args.audio,"filename":input.name,"content_type":input.mime}, "language":args.language, "prompt":args.prompt});
                remove_null_fields(&mut request);
                let input = match input.into_part() {
                    Ok(part) => part,
                    Err(error) => return Ok(failed(plan, "media_input_invalid", error)),
                };
                let mut observation = match OperationGuard::start(
                    registry.media_observer.clone(),
                    session_id,
                    &plan,
                    self.name(),
                    format!(
                        "{}/audio/transcriptions",
                        binding.base_url.trim_end_matches('/')
                    ),
                    &binding.model,
                    request.clone(),
                ) {
                    Ok(observation) => observation,
                    Err(error) => return Ok(failed(plan, "media_observer_failed", error)),
                };
                let response = match client
                    .transcribe(
                        &binding.model,
                        input,
                        args.language.as_deref(),
                        args.prompt.as_deref(),
                    )
                    .await
                {
                    Ok(response) => response,
                    Err(error) => return media_error(plan, error, &mut observation),
                };
                let observation_error = observation.finish(
                    MediaOperationPhase::Completed,
                    json!({"status":response.status,"request_id":response.request_id,"response":response.metadata}),
                );
                Ok(ToolExecutionOutcome::succeeded(
                    plan,
                    json!({"text":response.text,"request":observation.request,"response":response.metadata,"status":response.status,"request_id":response.request_id,"observation_error":observation_error}),
                ))
            }
        }
    }
}

fn read_input(registry: &ToolRegistry, id: &str, limit: usize) -> Result<MediaInput, String> {
    let artifact_id = ArtifactId::new(id);
    let state = super::research::load_state(&registry.project_root)?;
    let record = state
        .artifact(&artifact_id)
        .ok_or_else(|| format!("Artifact {id} not found"))?;
    let mime = record.media_type.clone();
    let name = record
        .source_path
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or("input")
        .to_owned();
    let bytes = read_artifact_bytes_bounded(&registry.project_root, &artifact_id, limit)
        .map_err(|error| error.message)?;
    Ok(MediaInput { name, mime, bytes })
}

fn artifact_arguments(
    session_id: &StreamId,
    plan: &ToolExecutionPlan,
    occurred_at: &str,
    index: u32,
    media_type: &str,
    parents: &[String],
    operation: (&str, &str),
) -> ArtifactStoreArgs {
    let identity = format!(
        "media:{}:{}:{index}",
        session_id.as_str(),
        plan.execution_id.as_str()
    );
    ArtifactStoreArgs {
        event_id: format!("{identity}:event"),
        occurred_at: occurred_at.to_owned(),
        artifact_id: identity,
        source_path: format!(
            "provider:{}/output-{}.{}",
            operation.0,
            index + 1,
            operation.1
        ),
        media_type: media_type.to_owned(),
        scope: ArtifactScope::Session {
            session_id: session_id.clone(),
        },
        toolchain_fingerprint: "media-http-v1".into(),
        parent_artifact_ids: parents.to_vec(),
        transform: (!parents.is_empty()).then(|| operation.0.to_owned()),
    }
}

fn failed(plan: ToolExecutionPlan, code: &str, message: impl ToString) -> ToolExecutionOutcome {
    ToolExecutionOutcome::failed(
        plan,
        code,
        json!({"error_code":code,"error":message.to_string()}),
    )
}

fn publication_failure(message: &str, observation_error: Option<&str>) -> String {
    let mut reason = format!("Provider completed; Artifact publication failed: {message}");
    if let Some(error) = observation_error {
        reason.push_str(&format!("; media observation failed: {error}"));
    }
    reason
}

fn invalid_response(
    plan: ToolExecutionPlan,
    message: String,
    observation: &mut OperationGuard,
    response: &Value,
    status: u16,
    request_id: Option<&str>,
) -> ToolExecutionOutcome {
    let observation_error = observation.finish(
        MediaOperationPhase::Failed,
        json!({"error":message,"response":response,"status":status,"request_id":request_id}),
    );
    ToolExecutionOutcome::failed(
        plan,
        "media_response_invalid",
        json!({"error_code":"media_response_invalid","error":message,"request":observation.request,"response":response,"status":status,"request_id":request_id,"observation_error":observation_error}),
    )
}

fn media_error(
    plan: ToolExecutionPlan,
    error: MediaError,
    observation: &mut OperationGuard,
) -> Result<ToolExecutionOutcome, ToolExecutionError> {
    match error {
        MediaError::Transport {
            source,
            status,
            request_id,
        } => {
            let mut message = format!("media transport failed after dispatch: {source}");
            if let Some(status) = status {
                message.push_str(&format!("; HTTP status: {status}"));
            }
            if let Some(request_id) = &request_id {
                message.push_str(&format!("; request ID: {request_id}"));
            }
            let mut details = json!({"error":message});
            if let Some(status) = status {
                details["status"] = json!(status);
            }
            if let Some(request_id) = request_id {
                details["request_id"] = json!(request_id);
            }
            let observation_error = observation.finish(MediaOperationPhase::Unknown, details);
            Err(ToolExecutionError::OutcomeUnknown {
                safe_reason: match observation_error {
                    Some(error) => format!("{message}; media observation failed: {error}"),
                    None => message,
                },
            })
        }
        error => {
            let message = error.to_string();
            let (status, request_id, response) = match &error {
                MediaError::Http {
                    status,
                    request_id,
                    body,
                } => (*status, request_id.as_deref(), Some(json!({"body":body}))),
                MediaError::Response {
                    status,
                    request_id,
                    response,
                    ..
                } => (*status, request_id.as_deref(), response.clone()),
                MediaError::Transport { .. } => unreachable!("transport errors are handled above"),
            };
            let observation_error = observation.finish(
                MediaOperationPhase::Failed,
                json!({"error":message,"status":status,"request_id":request_id,"response":response}),
            );
            Ok(ToolExecutionOutcome::failed(
                plan,
                "media_request_failed",
                json!({"error_code":"media_request_failed","error":message,"request":observation.request,"response":response,"status":status,"request_id":request_id,"observation_error":observation_error}),
            ))
        }
    }
}
