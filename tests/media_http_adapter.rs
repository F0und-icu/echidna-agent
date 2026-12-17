#[path = "../src/adapters/http_error_body.rs"]
mod http_error_body;
#[path = "../src/adapters/media/mod.rs"]
mod media;

mod adapters {
    pub(crate) use crate::http_error_body;
}

use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn fixture(
    status: &str,
    content_type: &str,
    body: &str,
) -> (String, tokio::task::JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nX-Request-Id: fixture-123\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            let n = stream.read(&mut chunk).await.unwrap();
            assert_ne!(n, 0);
            request.extend_from_slice(&chunk[..n]);
            if let Some(split) = request.windows(4).position(|window| window == b"\r\n\r\n") {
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
        stream.write_all(response.as_bytes()).await.unwrap();
        request
    });
    (url, task)
}

fn client(url: String) -> media::MediaHttpClient {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::AUTHORIZATION,
        "Bearer fixture-secret".parse().unwrap(),
    );
    media::MediaHttpClient::new(url, headers, Duration::from_secs(5), Duration::from_secs(5))
}

fn input(name: &str, mime: &str, bytes: &[u8]) -> media::MediaInput {
    media::MediaInput {
        name: name.into(),
        mime: mime.into(),
        bytes: bytes.into(),
    }
}

#[test]
fn audio_container_checks_distinguish_mpeg_from_aac() {
    assert!(media::audio_format::matches("mp3", &[0xff, 0xfb]));
    assert!(!media::audio_format::matches("mp3", &[0xff, 0xf1]));
    assert!(media::audio_format::matches("aac", &[0xff, 0xf1]));
    assert_eq!(media::audio_format::media_type("wav"), Some("audio/wav"));
}

#[tokio::test]
async fn legacy_error_body_reader_preserves_its_text_contract() {
    let (url, server) = fixture("502 Bad Gateway", "text/plain", "original error details").await;
    let response = reqwest::Client::new()
        .post(url)
        .body("x")
        .send()
        .await
        .unwrap();
    let body = http_error_body::read_bounded_http_error_body(
        response,
        http_error_body::MAX_HTTP_ERROR_BODY_BYTES,
    )
    .await;
    assert_eq!(body.to_string(), "original error details");
    server.await.unwrap();
}

#[tokio::test]
async fn image_generation_and_edit_preserve_actual_response_and_files() {
    let body = r#"{"created":12,"data":[{"b64_json":"aW1hZ2U="}],"usage":{"input_tokens":4,"output_tokens":5,"total_tokens":9},"output_format":"png"}"#;
    let (url, server) = fixture("200 OK", "application/json", body).await;
    let result = client(url)
        .json_image(
            serde_json::json!({"model":"image-model","prompt":"draw","size":"1024x1024"}),
            vec![],
        )
        .await
        .unwrap();
    assert_eq!(result.images, vec![b"image".to_vec()]);
    assert_eq!(result.status, 200);
    assert_eq!(result.metadata["usage"]["total_tokens"], 9);
    assert!(result.metadata["data"][0].get("b64_json").is_none());
    assert_eq!(result.request_id.as_deref(), Some("fixture-123"));
    let request = String::from_utf8(server.await.unwrap()).unwrap();
    assert!(request.starts_with("POST /v1/images/generations HTTP/1.1"));
    assert!(request.contains("Bearer fixture-secret"));
    assert!(request.contains("\"model\":\"image-model\""));

    let (url, server) = fixture("200 OK", "application/json", body).await;
    let result = client(url)
        .edit_image(
            "image-model",
            "change",
            vec![
                input("source.png", "image/png", b"source-image")
                    .into_part()
                    .unwrap(),
            ],
            Default::default(),
        )
        .await
        .unwrap();
    assert_eq!(result.images[0], b"image");
    let request = String::from_utf8(server.await.unwrap()).unwrap();
    assert!(request.starts_with("POST /v1/images/edits HTTP/1.1"));
    assert!(request.contains("name=\"image[]\"; filename=\"source.png\""));
    assert!(request.contains("Content-Type: image/png"));
    assert!(request.contains("source-image"));
}

#[tokio::test]
async fn speech_and_transcription_return_real_data_without_fabricated_usage() {
    let (url, server) = fixture("200 OK", "audio/mpeg", "audio bytes").await;
    let result = client(url)
        .speech("speech-model", "hello", "coral", "mp3", None)
        .await
        .unwrap();
    assert_eq!(result.bytes, b"audio bytes");
    assert_eq!(result.status, 200);
    assert_eq!(result.content_type.as_deref(), Some("audio/mpeg"));
    assert_eq!(result.request_id.as_deref(), Some("fixture-123"));
    let request = String::from_utf8(server.await.unwrap()).unwrap();
    assert!(request.starts_with("POST /v1/audio/speech HTTP/1.1"));
    assert!(request.contains("\"response_format\":\"mp3\""));
    assert!(!request.contains("instructions"));

    let (url, server) = fixture(
        "200 OK",
        "application/json",
        r#"{"text":"hello","languages":[{"code":"en"}]}"#,
    )
    .await;
    let result = client(url)
        .transcribe(
            "transcribe-model",
            input("sample.wav", "audio/wav", b"wave bytes")
                .into_part()
                .unwrap(),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(result.text, "hello");
    assert_eq!(result.status, 200);
    assert_eq!(result.request_id.as_deref(), Some("fixture-123"));
    assert!(result.metadata.get("usage").is_none());
    let request = String::from_utf8(server.await.unwrap()).unwrap();
    assert!(request.starts_with("POST /v1/audio/transcriptions HTTP/1.1"));
    assert!(request.contains("name=\"file\"; filename=\"sample.wav\""));
    assert!(request.contains("wave bytes"));
    assert!(!request.contains("name=\"language\""));
}

#[tokio::test]
async fn server_failures_and_malformed_successes_are_not_accepted() {
    let (url, server) = fixture(
        "429 Too Many Requests",
        "application/json",
        r#"{"error":"quota details"}"#,
    )
    .await;
    let error = match client(url)
        .json_image(
            serde_json::json!({"model":"image-model","prompt":"draw"}),
            vec![],
        )
        .await
    {
        Ok(_) => panic!("accepted error"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("429"));
    assert!(error.to_string().contains("quota details"));
    server.await.unwrap();

    for body in [r#"{"data":[]}"#, r#"{"data":[{"b64_json":"not-base64"}]}"#] {
        let (url, server) = fixture("200 OK", "application/json", body).await;
        assert!(
            client(url)
                .json_image(
                    serde_json::json!({"model":"image-model","prompt":"draw"}),
                    vec![]
                )
                .await
                .is_err()
        );
        server.await.unwrap();
    }
}
