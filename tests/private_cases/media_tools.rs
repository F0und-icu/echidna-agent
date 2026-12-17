use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use crate::adapters::artifact_store::LocalArtifactStore;
use crate::adapters::credentials::{
    AccountBoundCredential, CredentialResolution, CredentialSource, CredentialSourceError,
};
use crate::adapters::project_event_store::Project;
use crate::adapters::tools::{
    MediaBinding, MediaBindings, MediaCredential, MediaObserver, ToolRegistry,
    execute_artifact_bytes, publish_hosted_artifact,
};
use crate::domain::artifacts::{
    ArtifactId, ArtifactRecord, ArtifactScope, BlobId, ProviderArtifactProducer,
};
use crate::domain::events::{EventId, OccurredAt, StreamId};
use crate::domain::tools::{ExecutionId, ToolCall, ToolCallId, ToolName, ToolResultStatus};
use crate::ports::artifact::ArtifactStore;
use crate::ports::tool::ToolExecutor;
use crate::provider_composition::ProviderComposition;
use crate::support::TemporaryDirectory;

struct Credentials;
impl CredentialSource for Credentials {
    fn read(&self, reference: &str) -> Result<Option<String>, CredentialSourceError> {
        assert_eq!(reference, "CYBER_AGENT_TEST_API_KEY");
        Ok(Some("test-key".into()))
    }
}

fn binding(url: String, model: &str) -> MediaBinding {
    MediaBinding::new(
        url,
        model.into(),
        MediaCredential::Reference("CYBER_AGENT_TEST_API_KEY".into()),
        Arc::new(Credentials),
        Duration::from_secs(5),
        Duration::from_secs(5),
    )
}

async fn server(
    status: &str,
    content_type: &str,
    body: Vec<u8>,
) -> (String, tokio::task::JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let headers = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nX-Request-Id: provider-id\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_request(&mut socket).await;
        socket.write_all(headers.as_bytes()).await.unwrap();
        socket.write_all(&body).await.unwrap();
        request
    });
    (url, task)
}

async fn read_request(socket: &mut TcpStream) -> Vec<u8> {
    let mut request = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        let n = socket.read(&mut chunk).await.unwrap();
        assert_ne!(n, 0);
        request.extend_from_slice(&chunk[..n]);
        if let Some(split) = request.windows(4).position(|w| w == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&request[..split]);
            let length: usize = headers
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap();
            if request.len() >= split + 4 + length {
                break;
            }
        }
    }
    request
}

async fn tracked_server(
    status: &'static str,
    body: &'static [u8],
    truncated: bool,
) -> (String, oneshot::Sender<()>, tokio::task::JoinHandle<usize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (stop, mut stopped) = oneshot::channel();
    let task = tokio::spawn(async move {
        let mut count = 0;
        loop {
            tokio::select! {
                biased;
                accepted = listener.accept() => {
                    let (mut socket, _) = accepted.unwrap();
                    read_request(&mut socket).await;
                    count += 1;
                    let headers = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nX-Request-Id: provider-id\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len() + usize::from(truncated));
                    socket.write_all(headers.as_bytes()).await.unwrap();
                    socket.write_all(body).await.unwrap();
                }
                _ = &mut stopped => break,
            }
        }
        count
    });
    (url, stop, task)
}

async fn invoke(
    registry: &ToolRegistry,
    call_id: &str,
    name: &str,
    args: Value,
) -> crate::domain::tools::ToolExecutionOutcome {
    let call = ToolCall::new(ToolCallId::new(call_id), ToolName::new(name), args);
    let plan = registry
        .plan(ExecutionId::new(format!("execution-{call_id}")), call)
        .unwrap();
    registry.execute(plan).await.unwrap()
}

fn store_fixture_audio(registry: &ToolRegistry, project: &Project, media_type: &str) -> String {
    let artifact = "fixture-audio";
    let call = ToolCall::new(
        ToolCallId::new("fixture-audio-call"),
        ToolName::new("artifact_store"),
        json!({
            "event_id":"fixture-audio-event", "occurred_at":"unix:1.0", "artifact_id":artifact,
            "source_path":"fixture.wav", "media_type":media_type, "toolchain_fingerprint":"fixture"
        }),
    );
    let plan = registry
        .plan(ExecutionId::new("fixture-audio-execution"), call)
        .unwrap();
    let outcome = execute_artifact_bytes(project.root(), plan, b"RIFF\x04\0\0\0WAVE");
    assert_eq!(outcome.result.status, ToolResultStatus::Succeeded);
    artifact.to_owned()
}

#[tokio::test]
async fn complete_invalid_responses_preserve_failed_receipt_and_request_capture() {
    for (name, body) in [
        (
            "generate_image",
            &b"gateway reported an image quota problem"[..],
        ),
        (
            "transcribe_audio",
            &b"gateway reported an audio model problem"[..],
        ),
        ("generate_image", &b"\xff\xfe malformed response"[..]),
        ("generate_speech", &b""[..]),
        (
            "generate_image",
            &b"{\"data\":[{\"b64_json\":\"not-base64\"}],\"usage\":{\"total_tokens\":7}}"[..],
        ),
        ("transcribe_audio", &b"{\"language\":\"en\"}"[..]),
    ] {
        let directory = TemporaryDirectory::new("media-complete-invalid");
        let project = Project::initialize(directory.path()).unwrap();
        let (url, stop, server) = tracked_server("200 OK", body, false).await;
        let events = Arc::new(Mutex::new(Vec::new()));
        let observed = events.clone();
        let observer: MediaObserver = Arc::new(move |event| {
            observed
                .lock()
                .unwrap()
                .push(serde_json::to_value(event).unwrap());
            Ok(())
        });
        let session = StreamId::new("invalid-response-session");
        let registry = ToolRegistry::for_agent(project.root(), session.clone(), None, false)
            .with_media_operations(
                session,
                MediaBindings {
                    generate_image: Some(binding(url.clone(), "image-model")),
                    generate_speech: Some(binding(url.clone(), "speech-model")),
                    transcribe_audio: Some(binding(url.clone(), "audio-model")),
                    ..Default::default()
                },
                Some(observer),
            )
            .unwrap();
        let args = match name {
            "generate_image" => json!({"prompt":"fixture"}),
            "generate_speech" => json!({"input":"fixture", "voice":"coral"}),
            "transcribe_audio" => {
                json!({"audio":store_fixture_audio(&registry, &project, "audio/wav")})
            }
            _ => unreachable!(),
        };
        let outcome = invoke(&registry, "invalid-response", name, args).await;
        stop.send(()).unwrap();
        assert_eq!(
            server.await.unwrap(),
            1,
            "must not resend after a complete response"
        );
        assert_eq!(outcome.result.status, ToolResultStatus::Failed);
        assert_eq!(
            serde_json::to_value(&outcome.result).unwrap()["status"],
            "failed"
        );
        assert_eq!(outcome.receipt.status, ToolResultStatus::Failed);
        assert_eq!(
            outcome.receipt.execution_id.as_str(),
            "execution-invalid-response"
        );
        assert_eq!(outcome.result.output["failure"]["stage"], "execution");
        assert_eq!(outcome.result.output["status"], 200);
        assert_eq!(outcome.result.output["request_id"], "provider-id");
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["phase"], "started");
        assert_eq!(events[1]["phase"], "failed");
        assert_eq!(events[1]["details"]["status"], 200);
        assert_eq!(events[1]["details"]["request_id"], "provider-id");
        assert_eq!(outcome.result.output["request"], events[0]["details"]);
        assert_eq!(outcome.result.output["request"]["operation"], name);
        assert_eq!(
            outcome.result.output["request"]["endpoint"],
            format!(
                "{url}/{}",
                match name {
                    "generate_image" => "images/generations",
                    "generate_speech" => "audio/speech",
                    _ => "audio/transcriptions",
                }
            )
        );
        assert!(outcome.result.output["response"].is_object());
        if body.starts_with(b"gateway") {
            assert!(
                outcome.result.output["error"]
                    .as_str()
                    .unwrap()
                    .contains("JSON")
            );
            assert_eq!(
                outcome.result.output["response"]["body"],
                std::str::from_utf8(body).unwrap()
            );
            assert_eq!(
                events[1]["details"]["response"]["body"],
                std::str::from_utf8(body).unwrap()
            );
        }
        if body.starts_with(b"\xff") {
            assert_eq!(
                outcome.result.output["response"]["body_base64"],
                STANDARD.encode(body)
            );
            assert_eq!(
                events[1]["details"]["response"]["body_base64"],
                STANDARD.encode(body)
            );
        }
        if body.windows(9).any(|value| value == b"not-base6") {
            assert_eq!(
                outcome.result.output["response"]["usage"]["total_tokens"],
                7
            );
            assert!(
                !outcome.result.output["response"]
                    .to_string()
                    .contains("not-base64")
            );
        }
    }
}

#[tokio::test]
async fn interrupted_response_body_remains_unknown_and_has_no_terminal_receipt() {
    let directory = TemporaryDirectory::new("media-interrupted-body");
    let project = Project::initialize(directory.path()).unwrap();
    let (url, stop, server) = tracked_server("200 OK", b"{\"data\":[", true).await;
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = events.clone();
    let observer: MediaObserver = Arc::new(move |event| {
        observed
            .lock()
            .unwrap()
            .push(serde_json::to_value(event).unwrap());
        Ok(())
    });
    let session = StreamId::new("interrupted-response-session");
    let registry = ToolRegistry::for_agent(project.root(), session.clone(), None, false)
        .with_media_operations(
            session,
            MediaBindings {
                generate_image: Some(binding(url, "image-model")),
                ..Default::default()
            },
            Some(observer),
        )
        .unwrap();
    let call = ToolCall::new(
        ToolCallId::new("truncated"),
        ToolName::new("generate_image"),
        json!({"prompt":"fixture"}),
    );
    let plan = registry
        .plan(ExecutionId::new("truncated-execution"), call)
        .unwrap();
    let result = registry.execute(plan).await;
    stop.send(()).unwrap();
    assert_eq!(server.await.unwrap(), 1);
    assert!(matches!(
        result,
        Err(crate::ports::tool::ToolExecutionError::OutcomeUnknown { .. })
    ));
    let events = events.lock().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["phase"], "started");
    assert_eq!(events[1]["phase"], "unknown");
    assert_eq!(events[1]["details"]["status"], 200);
    assert_eq!(events[1]["details"]["request_id"], "provider-id");
}

#[tokio::test]
async fn interrupted_body_without_observer_reports_received_headers_and_stays_unknown() {
    for (status_line, status) in [("200 OK", 200), ("502 Bad Gateway", 502)] {
        let directory = TemporaryDirectory::new("media-interrupted-no-observer");
        let project = Project::initialize(directory.path()).unwrap();
        let (url, stop, server) = tracked_server(status_line, b"partial", true).await;
        let session = StreamId::new("interrupted-no-observer-session");
        let registry = ToolRegistry::for_agent(project.root(), session.clone(), None, false)
            .with_media_operations(
                session,
                MediaBindings {
                    generate_image: Some(binding(url, "image-model")),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let call = ToolCall::new(
            ToolCallId::new("truncated-no-observer"),
            ToolName::new("generate_image"),
            json!({"prompt":"fixture"}),
        );
        let plan = registry
            .plan(ExecutionId::new("truncated-no-observer-execution"), call)
            .unwrap();
        let result = registry.execute(plan).await;
        stop.send(()).unwrap();
        assert_eq!(server.await.unwrap(), 1);
        let Err(crate::ports::tool::ToolExecutionError::OutcomeUnknown { safe_reason }) = result
        else {
            panic!("interrupted response must not produce a terminal outcome");
        };
        assert!(safe_reason.contains(&format!("HTTP status: {status}")));
        assert!(safe_reason.contains("request ID: provider-id"));
    }
}

#[tokio::test]
async fn non_success_body_interruption_is_unknown_but_complete_non_utf8_is_failed() {
    for (body, truncated) in [
        (&b"partial upstream error"[..], true),
        (&b"\xff\xfe upstream error"[..], false),
    ] {
        let directory = TemporaryDirectory::new("media-http-error-body");
        let project = Project::initialize(directory.path()).unwrap();
        let (url, stop, server) = tracked_server("502 Bad Gateway", body, truncated).await;
        let events = Arc::new(Mutex::new(Vec::new()));
        let observed = events.clone();
        let observer: MediaObserver = Arc::new(move |event| {
            observed
                .lock()
                .unwrap()
                .push(serde_json::to_value(event).unwrap());
            Ok(())
        });
        let session = StreamId::new("http-error-body-session");
        let registry = ToolRegistry::for_agent(project.root(), session.clone(), None, false)
            .with_media_operations(
                session,
                MediaBindings {
                    generate_image: Some(binding(url, "image-model")),
                    ..Default::default()
                },
                Some(observer),
            )
            .unwrap();
        let call = ToolCall::new(
            ToolCallId::new("http-error"),
            ToolName::new("generate_image"),
            json!({"prompt":"fixture"}),
        );
        let plan = registry
            .plan(ExecutionId::new("http-error-execution"), call)
            .unwrap();
        let result = registry.execute(plan).await;
        stop.send(()).unwrap();
        assert_eq!(
            server.await.unwrap(),
            1,
            "must not resend after an HTTP error"
        );
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[1]["details"]["status"], 502);
        assert_eq!(events[1]["details"]["request_id"], "provider-id");
        if truncated {
            assert!(matches!(
                result,
                Err(crate::ports::tool::ToolExecutionError::OutcomeUnknown { .. })
            ));
            assert_eq!(events[1]["phase"], "unknown");
        } else {
            let outcome = result.unwrap();
            assert_eq!(outcome.result.status, ToolResultStatus::Failed);
            assert_eq!(outcome.receipt.status, ToolResultStatus::Failed);
            assert_eq!(outcome.result.output["status"], 502);
            assert_eq!(outcome.result.output["request_id"], "provider-id");
            assert_eq!(outcome.result.output["request"], events[0]["details"]);
            assert_eq!(
                outcome.result.output["response"]["body"],
                format!("non-UTF-8 error body (base64): {}", STANDARD.encode(body))
            );
            assert_eq!(events[1]["phase"], "failed");
        }
    }
}

#[tokio::test]
async fn invalid_multipart_mime_fails_before_start_or_dispatch() {
    let directory = TemporaryDirectory::new("media-invalid-mime");
    let project = Project::initialize(directory.path()).unwrap();
    let (url, stop, server) = tracked_server("200 OK", b"{}", false).await;
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = events.clone();
    let observer: MediaObserver = Arc::new(move |event| {
        observed
            .lock()
            .unwrap()
            .push(serde_json::to_value(event).unwrap());
        Ok(())
    });
    let session = StreamId::new("invalid-mime-session");
    let registry = ToolRegistry::for_agent(project.root(), session.clone(), None, false)
        .with_media_operations(
            session,
            MediaBindings {
                transcribe_audio: Some(binding(url, "audio-model")),
                ..Default::default()
            },
            Some(observer),
        )
        .unwrap();
    let audio = store_fixture_audio(&registry, &project, "audio/\ninvalid");
    let outcome = invoke(
        &registry,
        "bad-mime",
        "transcribe_audio",
        json!({"audio":audio}),
    )
    .await;
    stop.send(()).unwrap();
    assert_eq!(server.await.unwrap(), 0);
    assert_eq!(outcome.receipt.status, ToolResultStatus::Failed);
    assert!(outcome.result.output.get("request").is_none());
    assert!(events.lock().unwrap().is_empty());
}

fn png() -> Vec<u8> {
    let image = image::DynamicImage::new_rgb8(1, 1);
    let mut bytes = std::io::Cursor::new(Vec::new());
    image.write_to(&mut bytes, image::ImageFormat::Png).unwrap();
    bytes.into_inner()
}

#[test]
fn codex_images_follow_the_session_mapping_without_a_hosted_responses_tool() {
    let directory = TemporaryDirectory::new("codex-images");
    let store = directory
        .path()
        .canonicalize()
        .unwrap()
        .join("private-auth");
    let path = directory.path().join("provider.toml");
    let codex = crate::provider_config::fixture()
        .replacen(
            "http://127.0.0.1:1/v1",
            "https://chatgpt.com/backend-api/codex",
            1,
        )
        .replacen(
            "credential_ref = \"CYBER_AGENT_PRIMARY_API_KEY\"",
            &format!("codex_subscription = {{ account = \"fixture\", auth_store = {store:?} }}"),
            1,
        )
        .replacen("incremental_input = true", "incremental_input = false", 1)
        .replacen("image_input = false", "image_input = true", 1)
        .replace("context_window = 32768", "context_window = 272000");
    let declared = codex.replace(
        "[capability_mappings.text-v1]",
        "[capability_mappings.text-v1]\nhosted_image_generation = true",
    );
    let compose = |source: &str| {
        std::fs::write(&path, source).unwrap();
        let config = ProviderComposition::load(&path, Arc::new(Credentials)).unwrap();
        assert!(!config.primary_provider().hosted_image_default());
        assert!(config.primary_provider().hosted_image_model().is_none());
        let session = StreamId::new("codex-image-session");
        ToolRegistry::for_agent(directory.path(), session.clone(), None, false)
            .with_media_operations(session, config.media_bindings(), None)
            .unwrap()
    };
    let operations = |registry: &ToolRegistry| {
        registry
            .catalog()
            .into_iter()
            .filter(|spec| spec.version == "native-media-v1")
            .map(|spec| spec.name.to_string())
            .collect::<Vec<_>>()
    };
    let ordinary = compose(&codex);
    assert!(operations(&ordinary).is_empty());
    let active = compose(&declared);
    assert_eq!(operations(&active), ["edit_image", "generate_image"]);
    assert!(operations(&ordinary).is_empty());
    let generation_only =
        compose(&declared.replacen("image_input = true", "image_input = false", 1));
    assert_eq!(operations(&generation_only), ["generate_image"]);
    let public_subscription = declared
        .replace("codex_subscription =", "chatgpt_subscription =")
        .replace(
            "https://chatgpt.com/backend-api/codex",
            crate::adapters::subscription_auth::API_BASE_URL,
        );
    assert!(operations(&compose(&public_subscription)).is_empty());
    let dedicated = compose(&format!(
        "{}\n[agent_profiles.default.media]\nimage_provider = \"vision\"\n",
        declared.replace(
            "[capability_mappings.vision-v1]",
            "[capability_mappings.vision-v1]\nimage_edit = true"
        )
    ));
    active.replace_media_from(&dedicated);
    assert_eq!(operations(&active), ["edit_image"]);
    active.replace_media_from(&ordinary);
    assert!(operations(&active).is_empty());
    assert!(
        !store.exists(),
        "building a catalog must not read or create an OAuth store"
    );
}

struct CodexImages;
impl CredentialSource for CodexImages {
    fn read(&self, _: &str) -> Result<Option<String>, CredentialSourceError> {
        panic!("subscription requests must use the paired credential")
    }

    fn resolve(&self, reference: &str) -> CredentialResolution {
        assert_eq!(reference, "codex_subscription:fixture");
        CredentialResolution::PendingAccountBound(Box::pin(async {
            Ok(AccountBoundCredential::new(
                "fixture-bearer".into(),
                "fixture-account".into(),
            ))
        }))
    }
}

fn codex_image_binding(url: String, source: Arc<dyn CredentialSource>) -> MediaBinding {
    MediaBinding::new(
        url,
        MediaBinding::CODEX_IMAGE_MODEL.into(),
        MediaCredential::CodexSubscription("codex_subscription:fixture".into()),
        source,
        Duration::from_secs(5),
        Duration::from_secs(5),
    )
}

#[tokio::test]
async fn codex_images_generate_and_edit_artifacts_with_account_bound_json() {
    let directory = TemporaryDirectory::new("codex-media-wire");
    let project = Project::initialize(directory.path()).unwrap();
    let encoded = STANDARD.encode(png());
    let metadata = format!("{}null{}", r#"{"child":"#.repeat(128), "}".repeat(128));
    let response = format!(r#"{{"created":1,"data":[{{"b64_json":"{encoded}","generation_id":"generated","image_metadata":{metadata}}}],"usage":{{"total_tokens":19}}}}"#).into_bytes();
    let (generate_url, generate) = server("200 OK", "application/json", response.clone()).await;
    let (edit_url, edit) = server("200 OK", "application/json", response).await;
    let session = StreamId::new("codex-media");
    let registry = ToolRegistry::for_agent(project.root(), session.clone(), None, false)
        .with_media_operations(
            session,
            MediaBindings {
                generate_image: Some(codex_image_binding(generate_url, Arc::new(CodexImages))),
                edit_image: Some(codex_image_binding(edit_url, Arc::new(CodexImages))),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let wire = |raw: Vec<u8>, operation: &str| {
        let request = String::from_utf8(raw).unwrap();
        let (headers, body) = request.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with(&format!("POST /v1/images/{operation} HTTP/1.1")));
        let headers = headers.to_ascii_lowercase();
        assert!(headers.contains("authorization: bearer fixture-bearer"));
        assert!(headers.contains("chatgpt-account-id: fixture-account"));
        assert!(!headers.contains("x-codex-image-turn-id"));
        assert!(headers.contains("content-type: application/json"));
        serde_json::from_str::<Value>(body).unwrap()
    };
    let generated = invoke(
        &registry,
        "first",
        "generate_image",
        json!({"prompt":"draw"}),
    )
    .await;
    assert_eq!(generated.result.status, ToolResultStatus::Succeeded);
    let sent = wire(generate.await.unwrap(), "generations");
    assert_eq!(
        sent,
        json!({"model":"gpt-image-2","prompt":"draw","size":"auto","quality":"auto","background":"opaque"})
    );
    assert_eq!(generated.result.output["request"]["request"], sent);
    let image = &generated.result.output["response"]["data"][0];
    assert_eq!(image["generation_id"], "generated");
    assert_eq!(image["image_metadata_json"], metadata);
    assert_eq!(
        generated.result.output["response"]["usage"]["total_tokens"],
        19
    );
    let source = &generated.result.output["media"][0]["artifact_id"];
    let edited = invoke(
        &registry,
        "next",
        "edit_image",
        json!({"prompt":"edit","images":[source],"background":"transparent","quality":"high"}),
    )
    .await;
    assert_eq!(edited.result.status, ToolResultStatus::Succeeded);
    assert_eq!(edited.receipt.output_artifact_ids.len(), 1);
    let sent = wire(edit.await.unwrap(), "edits");
    assert_eq!(
        sent,
        json!({"model":"gpt-image-2","prompt":"edit","size":"auto","quality":"high","background":"transparent",
        "images":[{"image_url":format!("data:image/png;base64,{encoded}")}]})
    );
    assert_eq!(
        &edited.result.output["request"]["request"]["image_files"][0]["artifact_id"],
        source
    );
    for result in [generated, edited] {
        let output = result.result.output.to_string();
        assert!(!output.contains(&encoded));
        assert!(!output.contains("fixture-bearer"));
    }
}

#[tokio::test]
async fn codex_images_refuse_unbound_credentials_and_surface_quota_failures_once() {
    let directory = TemporaryDirectory::new("codex-media-errors");
    let project = Project::initialize(directory.path()).unwrap();
    let (url, stop, count) =
        tracked_server("429 Too Many Requests", br#"{"error":"quota"}"#, false).await;
    let registry = |source| {
        let session = StreamId::new("codex-errors");
        ToolRegistry::for_agent(project.root(), session.clone(), None, false)
            .with_media_operations(
                session,
                MediaBindings {
                    generate_image: Some(codex_image_binding(url.clone(), source)),
                    edit_image: Some(codex_image_binding(url.clone(), Arc::new(CodexImages))),
                    ..Default::default()
                },
                None,
            )
            .unwrap()
    };
    struct Unbound;
    impl CredentialSource for Unbound {
        fn read(&self, _: &str) -> Result<Option<String>, CredentialSourceError> {
            Ok(Some("unbound-fixture-key".into()))
        }
    }
    let invalid = registry(Arc::new(Unbound));
    let denied = invoke(
        &invalid,
        "unbound",
        "generate_image",
        json!({"prompt":"draw"}),
    )
    .await;
    assert_eq!(
        denied.result.output["error_code"],
        "media_credential_unavailable"
    );
    let active = registry(Arc::new(CodexImages));
    let invalid_input = store_fixture_audio(&active, &project, "image/\ninvalid");
    let bad_edit = invoke(
        &active,
        "invalid-input",
        "edit_image",
        json!({"prompt":"edit","images":[invalid_input]}),
    )
    .await;
    assert_eq!(bad_edit.result.output["error_code"], "media_input_invalid");
    assert!(bad_edit.result.output.get("request").is_none());
    let rejected = invoke(
        &active,
        "limited",
        "generate_image",
        json!({"prompt":"draw"}),
    )
    .await;
    assert_eq!(rejected.result.status, ToolResultStatus::Failed);
    assert_eq!(rejected.result.output["status"], 429);
    assert!(rejected.result.output.to_string().contains("quota"));
    assert!(rejected.receipt.output_artifact_ids.is_empty());
    stop.send(()).unwrap();
    assert_eq!(count.await.unwrap(), 1);
}

#[tokio::test]
async fn configured_tools_publish_real_media_and_reopen_for_edit_and_transcription() {
    let directory = TemporaryDirectory::new("media-tools");
    let project = Project::initialize(directory.path()).unwrap();
    let image_bytes = png();
    let image_reply = json!({"data":[{"b64_json":STANDARD.encode(&image_bytes)}],"output_format":"png","usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5}}).to_string().into_bytes();
    let (generate_url, generate) = server("200 OK", "application/json", image_reply.clone()).await;
    let (edit_url, edit) = server("200 OK", "application/json", image_reply).await;
    let audio_bytes = b"RIFF\x04\0\0\0WAVE".to_vec();
    let (speech_url, speech) = server("200 OK", "audio/wav", audio_bytes.clone()).await;
    let (transcribe_url, transcribe) = server(
        "200 OK",
        "application/json",
        br#"{"text":"hello"}"#.to_vec(),
    )
    .await;
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = events.clone();
    let observer: MediaObserver = Arc::new(move |event| {
        observed
            .lock()
            .unwrap()
            .push(serde_json::to_value(event).unwrap());
        Ok(())
    });
    let session = StreamId::new("media-test-session");
    let registry = ToolRegistry::for_agent(project.root(), session.clone(), None, false)
        .with_media_operations(
            session,
            MediaBindings {
                generate_image: Some(binding(generate_url, "image-model")),
                edit_image: Some(binding(edit_url, "image-model")),
                generate_speech: Some(binding(speech_url, "speech-model")),
                transcribe_audio: Some(binding(transcribe_url, "transcribe-model")),
            },
            Some(observer),
        )
        .unwrap();
    let generated = invoke(
        &registry,
        "generate",
        "generate_image",
        json!({"prompt":"fixture"}),
    )
    .await;
    assert_eq!(generated.result.status, ToolResultStatus::Succeeded);
    assert_eq!(
        serde_json::to_value(&generated.result).unwrap()["status"],
        "succeeded"
    );
    assert_eq!(
        generated.result.output["request"]["operation"],
        "generate_image"
    );
    assert_eq!(
        generated.result.output["request"]["request"]["prompt"],
        "fixture"
    );
    assert_eq!(generated.result.output["status"], 200);
    assert_eq!(generated.receipt.output_artifact_ids.len(), 1);
    let image_ref = generated.result.output["media"][0]["artifact_id"]
        .as_str()
        .unwrap();
    let image_blob = BlobId::new(
        generated.result.output["media"][0]["blob_id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let reopened = Project::discover(directory.path()).unwrap();
    assert_eq!(
        LocalArtifactStore::for_project(&reopened)
            .read_blob(&image_blob)
            .unwrap(),
        image_bytes
    );
    assert_eq!(
        generated.result.output["response"]["usage"]["total_tokens"],
        5
    );
    let edited = invoke(
        &registry,
        "edit",
        "edit_image",
        json!({"prompt":"change", "images":[image_ref]}),
    )
    .await;
    assert_eq!(edited.result.status, ToolResultStatus::Succeeded);
    let speech_result = invoke(
        &registry,
        "speech",
        "generate_speech",
        json!({"input":"hello", "voice":"coral", "format":"wav"}),
    )
    .await;
    assert_eq!(speech_result.result.status, ToolResultStatus::Succeeded);
    let audio_ref = speech_result.result.output["media"][0]["artifact_id"]
        .as_str()
        .unwrap();
    let audio_blob = BlobId::new(
        speech_result.result.output["media"][0]["blob_id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        LocalArtifactStore::for_project(&reopened)
            .read_blob(&audio_blob)
            .unwrap(),
        audio_bytes
    );
    let transcript = invoke(
        &registry,
        "transcribe",
        "transcribe_audio",
        json!({"audio":audio_ref}),
    )
    .await;
    assert_eq!(transcript.result.status, ToolResultStatus::Succeeded);
    assert_eq!(transcript.result.output["text"], "hello");
    assert!(transcript.result.output["response"].get("usage").is_none());
    let edit_request = edit.await.unwrap();
    assert!(String::from_utf8_lossy(&edit_request).contains("name=\"image[]\""));
    assert!(
        edit_request
            .windows(image_bytes.len())
            .any(|part| part == image_bytes)
    );
    assert!(
        String::from_utf8(transcribe.await.unwrap())
            .unwrap()
            .contains(".wav\"")
    );
    generate.await.unwrap();
    speech.await.unwrap();
    let events = events.lock().unwrap();
    assert_eq!(events.len(), 8);
    assert_eq!(events[0]["details"], generated.result.output["request"]);
    assert_eq!(events[2]["details"], edited.result.output["request"]);
    assert_eq!(events[4]["details"], speech_result.result.output["request"]);
    assert_eq!(events[6]["details"], transcript.result.output["request"]);
    for pair in events.chunks_exact(2) {
        assert_eq!(pair[0]["phase"], "started");
        assert_eq!(pair[1]["phase"], "completed");
    }
    assert!(
        events[1]["details"]["response"]["data"][0]
            .get("b64_json")
            .is_none()
    );
}

#[tokio::test]
async fn enabled_catalog_http_failures_and_invalid_bytes_are_truthful() {
    let directory = TemporaryDirectory::new("media-errors");
    let project = Project::initialize(directory.path()).unwrap();
    let (url, server) = server(
        "429 Too Many Requests",
        "application/json",
        br#"{"error":"quota"}"#.to_vec(),
    )
    .await;
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = events.clone();
    let observer: MediaObserver = Arc::new(move |event| {
        observed
            .lock()
            .unwrap()
            .push(serde_json::to_value(event).unwrap());
        Ok(())
    });
    let session = StreamId::new("media-errors-session");
    let registry = ToolRegistry::for_agent(project.root(), session.clone(), None, false)
        .with_media_operations(
            session,
            MediaBindings {
                generate_image: Some(binding(url, "image-model")),
                ..Default::default()
            },
            Some(observer),
        )
        .unwrap();
    let names: Vec<_> = registry
        .catalog()
        .into_iter()
        .map(|spec| spec.name.to_string())
        .collect();
    assert!(names.iter().any(|name| name == "generate_image"));
    assert!(!names.iter().any(|name| name == "generate_speech"));
    let result = invoke(
        &registry,
        "failure",
        "generate_image",
        json!({"prompt":"fixture"}),
    )
    .await;
    assert_eq!(result.result.status, ToolResultStatus::Failed);
    assert!(result.receipt.output_artifact_ids.is_empty());
    assert!(result.result.output.to_string().contains("quota"));
    server.await.unwrap();
    let events = events.lock().unwrap();
    assert_eq!(events[0]["phase"], "started");
    assert_eq!(events[1]["phase"], "failed");
    assert_eq!(events[1]["details"]["request_id"], "provider-id");
    assert_eq!(events[1]["details"]["status"], 429);
    assert_eq!(result.result.output["request"], events[0]["details"]);
    assert_eq!(
        result.result.output["response"]["body"],
        "{\"error\":\"quota\"}"
    );
    assert!(
        events[1]["details"]["error"]
            .as_str()
            .unwrap()
            .contains("429")
    );
}

#[tokio::test]
async fn invalid_image_and_observer_failure_do_not_publish_or_send_again() {
    let directory = TemporaryDirectory::new("media-invalid");
    let project = Project::initialize(directory.path()).unwrap();
    let reply =
        json!({"data":[{"b64_json":STANDARD.encode(b"not an image")}],"output_format":"png","usage":{"total_tokens":5}})
            .to_string()
            .into_bytes();
    let (url, first_server) = server("200 OK", "application/json", reply).await;
    let session = StreamId::new("media-invalid-session");
    let registry = ToolRegistry::for_agent(project.root(), session.clone(), None, false)
        .with_media_operations(
            session,
            MediaBindings {
                generate_image: Some(binding(url, "image-model")),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let outcome = invoke(
        &registry,
        "invalid",
        "generate_image",
        json!({"prompt":"fixture"}),
    )
    .await;
    assert_eq!(outcome.result.status, ToolResultStatus::Failed);
    assert!(outcome.receipt.output_artifact_ids.is_empty());
    assert!(
        outcome
            .result
            .output
            .to_string()
            .contains("invalid image/png")
    );
    assert_eq!(
        outcome.result.output["response"]["usage"]["total_tokens"],
        5
    );
    first_server.await.unwrap();

    let (url, server) = server("200 OK", "application/json", Vec::new()).await;
    let observer: MediaObserver = Arc::new(|_| Err("observer unavailable".into()));
    let session = StreamId::new("media-observer-session");
    let registry = ToolRegistry::for_agent(project.root(), session.clone(), None, false)
        .with_media_operations(
            session,
            MediaBindings {
                generate_image: Some(binding(url, "image-model")),
                ..Default::default()
            },
            Some(observer),
        )
        .unwrap();
    let outcome = invoke(
        &registry,
        "observer",
        "generate_image",
        json!({"prompt":"fixture"}),
    )
    .await;
    assert_eq!(outcome.result.status, ToolResultStatus::Failed);
    assert!(
        outcome
            .result
            .output
            .to_string()
            .contains("observer unavailable")
    );
    assert!(
        !server.is_finished(),
        "no request was sent when started observation failed"
    );
    server.abort();
}

#[tokio::test]
async fn in_flight_deadline_reports_unknown_without_a_fabricated_receipt() {
    let directory = TemporaryDirectory::new("media-unknown");
    let project = Project::initialize(directory.path()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (_stream, _) = listener.accept().await.unwrap();
        std::future::pending::<()>().await;
    });
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = events.clone();
    let observer: MediaObserver = Arc::new(move |event| {
        observed
            .lock()
            .unwrap()
            .push(serde_json::to_value(event).unwrap());
        Ok(())
    });
    let session = StreamId::new("media-unknown-session");
    let registry = ToolRegistry::for_agent(project.root(), session.clone(), None, false)
        .with_media_operations(
            session,
            MediaBindings {
                generate_image: Some(binding(url, "image-model")),
                ..Default::default()
            },
            Some(observer),
        )
        .unwrap();
    let call = ToolCall::new(
        ToolCallId::new("timeout"),
        ToolName::new("generate_image"),
        json!({"prompt":"fixture"}),
    );
    let mut plan = registry
        .plan(ExecutionId::new("timeout-execution"), call)
        .unwrap();
    plan.timeout_ms = 100;
    let error = match registry.execute(plan).await {
        Ok(_) => panic!("deadline produced a false terminal outcome"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        crate::ports::tool::ToolExecutionError::OutcomeUnknown { .. }
    ));
    let events = events.lock().unwrap();
    assert_eq!(events[0]["phase"], "started");
    assert_eq!(events[1]["phase"], "unknown");
    assert!(events[1]["details"].get("status").is_none());
    assert!(events[1]["details"].get("request_id").is_none());
    server.abort();
}

#[test]
fn operator_artifact_publishes_the_validated_snapshot_after_source_changes() {
    let directory = TemporaryDirectory::new("media-intake-snapshot");
    let project = Project::initialize(directory.path()).unwrap();
    let path = project.root().join("input.wav");
    let validated = b"RIFF\x04\0\0\0WAVE";
    std::fs::write(&path, validated).unwrap();
    let session = StreamId::new("intake-session");
    let registry = ToolRegistry::for_agent(project.root(), session, None, false);
    let call = ToolCall::new(
        ToolCallId::new("intake-call"),
        ToolName::new("artifact_store"),
        json!({
            "event_id":"intake-event", "occurred_at":"unix:1.0", "artifact_id":"intake-artifact", "source_path":path.to_str().unwrap(), "media_type":"audio/wav", "toolchain_fingerprint":"fixture"
        }),
    );
    let plan = registry
        .plan(ExecutionId::new("intake-execution"), call)
        .unwrap();
    std::fs::write(&path, b"changed").unwrap();
    let outcome = execute_artifact_bytes(project.root(), plan, validated);
    assert_eq!(outcome.result.status, ToolResultStatus::Succeeded);
    assert_eq!(outcome.receipt.output_artifact_ids.len(), 1);
    let blob = BlobId::new(outcome.result.output["blob"]["blob_id"].as_str().unwrap()).unwrap();
    assert_eq!(
        LocalArtifactStore::for_project(&project)
            .read_blob(&blob)
            .unwrap(),
        validated
    );
    assert_eq!(outcome.result.output["artifact"]["media_type"], "audio/wav");
}

#[test]
fn hosted_artifact_uses_provider_provenance_and_the_actual_blob() {
    let directory = TemporaryDirectory::new("hosted-media-publication");
    let project = Project::initialize(directory.path()).unwrap();
    let record = ArtifactRecord {
        id: ArtifactId::new("hosted-image"),
        blob_id: BlobId::new("0".repeat(64)).unwrap(),
        media_type: "image/png".into(),
        size_bytes: 0,
        source_path: "image.png".into(),
        created_by_event_id: EventId::new("hosted-image-event"),
        produced_by_tool_call_id: None,
        provider_sample: Some(ProviderArtifactProducer {
            request_audit_event_id: EventId::new("fixture-audit"),
            output_item_id: "fixture-item".into(),
            provider_binding: "8".repeat(64),
        }),
        scope: ArtifactScope::Session {
            session_id: StreamId::new("hosted-session"),
        },
        toolchain_fingerprint: "fixture-hosted".into(),
        parent_artifact_ids: vec![],
        transform: None,
    };
    let bytes = png();
    let published = publish_hosted_artifact(
        project.root(),
        record.clone(),
        OccurredAt::new("unix:1.0"),
        &bytes,
    )
    .unwrap_or_else(|error| panic!("{}: {}", error.code, error.message));
    assert_eq!(published.record.size_bytes, bytes.len() as u64);
    assert_eq!(published.record.produced_by_tool_call_id, None);
    assert_eq!(published.record.provider_sample, record.provider_sample);
    assert_eq!(
        LocalArtifactStore::for_project(&project)
            .read_blob(&published.record.blob_id)
            .unwrap(),
        bytes
    );
    let duplicate =
        publish_hosted_artifact(project.root(), record, OccurredAt::new("unix:1.0"), &bytes);
    assert!(duplicate.is_err());
    let events = std::fs::read_to_string(project.root().join(".echidna/research.jsonl")).unwrap();
    assert_eq!(events.lines().count(), 1);
    let event: Value = serde_json::from_str(events.lines().next().unwrap()).unwrap();
    assert_eq!(event["payload"]["data"]["artifact_schema_version"], 3);
}

#[test]
fn idle_reload_replaces_only_the_selected_media_tools() {
    let session = StreamId::new("media-reload-session");
    let original = ToolRegistry::for_agent("/fixture", session.clone(), None, false)
        .with_media_operations(
            session.clone(),
            MediaBindings {
                generate_image: Some(binding("http://127.0.0.1:1/v1".into(), "image-model")),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let candidate = ToolRegistry::for_agent("/fixture", session.clone(), None, false)
        .with_media_operations(
            session,
            MediaBindings {
                generate_speech: Some(binding("http://127.0.0.1:1/v1".into(), "speech-model")),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    original.replace_media_from(&candidate);
    let catalog = original.catalog();
    assert!(
        !catalog
            .iter()
            .any(|spec| spec.name.as_str() == "generate_image")
    );
    assert!(
        catalog.iter().any(
            |spec| spec.name.as_str() == "generate_speech" && spec.version == "native-media-v1"
        )
    );
    assert!(
        catalog
            .iter()
            .any(|spec| spec.name.as_str() == "artifact_store")
    );
}

#[tokio::test]
async fn completed_observation_failure_preserves_real_success() {
    let directory = TemporaryDirectory::new("media-observer-failure");
    let project = Project::initialize(directory.path()).unwrap();
    let reply = json!({"data":[{"b64_json":STANDARD.encode(png())}],"output_format":"png"})
        .to_string()
        .into_bytes();
    let (url, server) = server("200 OK", "application/json", reply).await;
    let observer: MediaObserver = Arc::new(|event| {
        if serde_json::to_value(event).unwrap()["phase"] == "completed" {
            Err("display disconnected".into())
        } else {
            Ok(())
        }
    });
    let session = StreamId::new("observer-result-session");
    let registry = ToolRegistry::for_agent(project.root(), session.clone(), None, false)
        .with_media_operations(
            session,
            MediaBindings {
                generate_image: Some(binding(url, "image-model")),
                ..Default::default()
            },
            Some(observer),
        )
        .unwrap();
    let outcome = invoke(
        &registry,
        "completed-observer",
        "generate_image",
        json!({"prompt":"fixture"}),
    )
    .await;
    assert_eq!(outcome.result.status, ToolResultStatus::Succeeded);
    assert_eq!(outcome.receipt.output_artifact_ids.len(), 1);
    assert_eq!(
        outcome.result.output["observation_error"],
        "display disconnected"
    );
    server.await.unwrap();
}

#[test]
fn external_definition_inherits_only_bound_native_media_and_respects_hidden() {
    use crate::domain::agent_definition::{
        AgentConfiguredContext, AgentContextSelection, AgentDefinition, AgentId, AgentInstructions,
        AgentMemoryScope, AgentToolExposure, DefinitionSourceLocator, InstructionSnapshot,
        InstructionSourceLocator,
    };
    use crate::domain::tools::ToolExposure;
    use std::collections::BTreeMap;
    let definition = |exposures| {
        let snapshot = |name: &str| {
            InstructionSnapshot::loaded(
                format!("Fixture {name}."),
                InstructionSourceLocator::Local {
                    path: format!("/fixture/{name}.md").into(),
                },
            )
            .unwrap()
        };
        AgentDefinition::loaded(
            DefinitionSourceLocator::Local {
                manifest_path: "/fixture/agent.toml".into(),
            },
            AgentId::new("media-definition").unwrap(),
            "Media fixture".into(),
            AgentInstructions::new(snapshot("persona"), snapshot("work"), vec![]).unwrap(),
            AgentContextSelection::new(
                AgentConfiguredContext::None,
                AgentConfiguredContext::None,
                AgentMemoryScope::None,
            ),
            AgentToolExposure::new(exposures),
            None,
            None,
        )
        .unwrap()
    };
    let session = StreamId::new("media-exposure-session");
    let registry = ToolRegistry::for_agent("/fixture", session.clone(), None, false)
        .with_media_operations(
            session,
            MediaBindings {
                generate_image: Some(binding("http://127.0.0.1:1/v1".into(), "image-model")),
                edit_image: Some(binding("http://127.0.0.1:1/v1".into(), "image-model")),
                generate_speech: Some(binding("http://127.0.0.1:1/v1".into(), "speech-model")),
                transcribe_audio: Some(binding("http://127.0.0.1:1/v1".into(), "audio-model")),
            },
            None,
        )
        .unwrap();
    let catalog = registry.catalog();
    let inherited = definition(BTreeMap::new())
        .tool_exposure_for(&catalog)
        .unwrap();
    for name in [
        "generate_image",
        "edit_image",
        "generate_speech",
        "transcribe_audio",
    ] {
        assert_eq!(
            inherited.exposure_for(&ToolName::new(name), ToolExposure::Hidden),
            ToolExposure::Direct
        );
    }
    let hidden = definition(BTreeMap::from([(
        ToolName::new("generate_image"),
        ToolExposure::Hidden,
    )]))
    .tool_exposure_for(&catalog)
    .unwrap();
    assert_eq!(
        hidden.exposure_for(&ToolName::new("generate_image"), ToolExposure::Direct),
        ToolExposure::Hidden
    );
    let mut mcp_named = catalog
        .iter()
        .find(|spec| spec.name.as_str() == "generate_image")
        .unwrap()
        .clone();
    mcp_named.version = "mcp-fixture".into();
    let mcp_plan = definition(BTreeMap::new())
        .tool_exposure_for(&[mcp_named])
        .unwrap();
    assert_eq!(
        mcp_plan.exposure_for(&ToolName::new("generate_image"), ToolExposure::Direct),
        ToolExposure::Hidden
    );
    let unconfigured = ToolRegistry::for_agent("/fixture", StreamId::new("no-media"), None, false);
    assert!(
        !unconfigured
            .catalog()
            .iter()
            .any(|spec| spec.name.as_str() == "generate_image")
    );
}
