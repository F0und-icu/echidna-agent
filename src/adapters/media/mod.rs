//! Dedicated Images and Audio HTTP operations. No operation is retried here.

pub(crate) mod audio_format;

use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::header::CONTENT_TYPE;
use reqwest::multipart::{Form, Part};
use serde_json::{Value, json};

use crate::adapters::http_error_body::{MAX_HTTP_ERROR_BODY_BYTES, read_bounded_http_error_bytes};

pub(crate) struct MediaHttpClient {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
}

pub(crate) struct MediaInput {
    pub name: String,
    pub mime: String,
    pub bytes: Vec<u8>,
}

#[derive(Default)]
pub(crate) struct ImageOptions {
    pub n: Option<u32>,
    pub size: Option<String>,
    pub quality: Option<String>,
    pub background: Option<String>,
    pub output_format: Option<String>,
}

pub(crate) struct ImageResponse {
    pub status: u16,
    pub images: Vec<Vec<u8>>,
    /// Actual response fields with binary payloads removed.
    pub metadata: Value,
    pub request_id: Option<String>,
}

pub(crate) struct BinaryResponse {
    pub status: u16,
    pub bytes: Vec<u8>,
    pub content_type: Option<String>,
    pub request_id: Option<String>,
}

pub(crate) struct TranscriptionResponse {
    pub status: u16,
    pub text: String,
    pub metadata: Value,
    pub request_id: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum MediaError {
    #[error("media request failed: {source}")]
    Transport {
        #[source]
        source: reqwest::Error,
        status: Option<u16>,
        request_id: Option<String>,
    },
    #[error("media server returned HTTP {status}: {body}")]
    Http {
        status: u16,
        body: String,
        request_id: Option<String>,
    },
    #[error("invalid media response (HTTP {status}): {message}")]
    Response {
        status: u16,
        request_id: Option<String>,
        message: String,
        response: Option<Value>,
    },
}

impl From<reqwest::Error> for MediaError {
    fn from(source: reqwest::Error) -> Self {
        Self::Transport {
            source,
            status: None,
            request_id: None,
        }
    }
}

fn body_error(source: reqwest::Error, status: u16, request_id: &Option<String>) -> MediaError {
    MediaError::Transport {
        source,
        status: Some(status),
        request_id: request_id.clone(),
    }
}

impl MediaHttpClient {
    pub fn new(
        base_url: String,
        api_key: String,
        connect_timeout: Duration,
        read_timeout: Duration,
    ) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(connect_timeout)
            .read_timeout(read_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("media HTTP client initialization failed");
        Self {
            client,
            base_url,
            api_key,
        }
    }

    pub async fn generate_image(
        &self,
        model: &str,
        prompt: &str,
        options: ImageOptions,
    ) -> Result<ImageResponse, MediaError> {
        let mut body = json!({"model": model, "prompt": prompt});
        let object = body.as_object_mut().expect("fixed JSON object");
        if let Some(n) = options.n {
            object.insert("n".into(), json!(n));
        }
        for (key, value) in options.fields() {
            if let Some(value) = value {
                object.insert(key.into(), json!(value));
            }
        }
        let response = self
            .send(
                self.client
                    .post(self.endpoint("images/generations"))
                    .bearer_auth(&self.api_key)
                    .json(&body),
            )
            .await?;
        decode_images(response).await
    }

    pub async fn edit_image(
        &self,
        model: &str,
        prompt: &str,
        images: Vec<Part>,
        options: ImageOptions,
    ) -> Result<ImageResponse, MediaError> {
        let mut form = Form::new()
            .text("model", model.to_owned())
            .text("prompt", prompt.to_owned());
        if let Some(n) = options.n {
            form = form.text("n", n.to_string());
        }
        for (key, value) in options.fields() {
            if let Some(value) = value {
                form = form.text(key, value);
            }
        }
        for part in images {
            form = form.part("image[]", part);
        }
        let response = self
            .send(
                self.client
                    .post(self.endpoint("images/edits"))
                    .bearer_auth(&self.api_key)
                    .multipart(form),
            )
            .await?;
        decode_images(response).await
    }

    pub async fn speech(
        &self,
        model: &str,
        input: &str,
        voice: &str,
        format: &str,
        instructions: Option<&str>,
    ) -> Result<BinaryResponse, MediaError> {
        let mut body =
            json!({"model": model, "input": input, "voice": voice, "response_format": format});
        if let Some(instructions) = instructions {
            body["instructions"] = json!(instructions);
        }
        let response = self
            .send(
                self.client
                    .post(self.endpoint("audio/speech"))
                    .bearer_auth(&self.api_key)
                    .json(&body),
            )
            .await?;
        let request_id = request_id(&response);
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let bytes = response
            .bytes()
            .await
            .map_err(|error| body_error(error, status, &request_id))?
            .to_vec();
        if bytes.is_empty() {
            return Err(response_error(
                status,
                &request_id,
                "empty speech body",
                Some(json!({"content_type":content_type,"body_bytes":0})),
            ));
        }
        Ok(BinaryResponse {
            status,
            bytes,
            content_type,
            request_id,
        })
    }

    pub async fn transcribe(
        &self,
        model: &str,
        input: Part,
        language: Option<&str>,
        prompt: Option<&str>,
    ) -> Result<TranscriptionResponse, MediaError> {
        let mut form = Form::new()
            .text("model", model.to_owned())
            .part("file", input);
        if let Some(language) = language {
            form = form.text("language", language.to_owned());
        }
        if let Some(prompt) = prompt {
            form = form.text("prompt", prompt.to_owned());
        }
        let response = self
            .send(
                self.client
                    .post(self.endpoint("audio/transcriptions"))
                    .bearer_auth(&self.api_key)
                    .multipart(form),
            )
            .await?;
        let request_id = request_id(&response);
        let status = response.status().as_u16();
        let body = response
            .bytes()
            .await
            .map_err(|error| body_error(error, status, &request_id))?;
        let metadata: Value = serde_json::from_slice(&body).map_err(|error| {
            response_error(
                status,
                &request_id,
                format!("invalid transcription JSON: {error}"),
                Some(malformed_body(&body)),
            )
        })?;
        let text = metadata
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                response_error(
                    status,
                    &request_id,
                    "transcription has no text field",
                    Some(metadata.clone()),
                )
            })?
            .to_owned();
        Ok(TranscriptionResponse {
            status,
            text,
            metadata,
            request_id,
        })
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}/{path}", self.base_url.trim_end_matches('/'))
    }

    async fn send(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, MediaError> {
        let response = request.send().await?;
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status().as_u16();
        let request_id = request_id(&response);
        let body = match read_bounded_http_error_bytes(response, MAX_HTTP_ERROR_BODY_BYTES)
            .await
            .map_err(|error| body_error(error, status, &request_id))?
        {
            Some(body) => match String::from_utf8(body) {
                Ok(body) => body,
                Err(error) => format!(
                    "non-UTF-8 error body (base64): {}",
                    STANDARD.encode(error.into_bytes())
                ),
            },
            None => "error body exceeds the configured read limit".to_owned(),
        };
        Err(MediaError::Http {
            status,
            body,
            request_id,
        })
    }
}

impl ImageOptions {
    fn fields(self) -> [(&'static str, Option<String>); 4] {
        [
            ("size", self.size),
            ("quality", self.quality),
            ("background", self.background),
            ("output_format", self.output_format),
        ]
    }
}

impl MediaInput {
    pub fn into_part(self) -> Result<Part, reqwest::Error> {
        Part::bytes(self.bytes)
            .file_name(self.name)
            .mime_str(&self.mime)
    }
}

fn request_id(response: &reqwest::Response) -> Option<String> {
    response
        .headers()
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

async fn decode_images(response: reqwest::Response) -> Result<ImageResponse, MediaError> {
    let request_id = request_id(&response);
    let status = response.status().as_u16();
    let body = response
        .bytes()
        .await
        .map_err(|error| body_error(error, status, &request_id))?;
    let mut metadata: Value = serde_json::from_slice(&body).map_err(|error| {
        response_error(
            status,
            &request_id,
            format!("invalid image JSON: {error}"),
            Some(malformed_body(&body)),
        )
    })?;
    let Some(data) = metadata.get_mut("data").and_then(Value::as_array_mut) else {
        return Err(response_error(
            status,
            &request_id,
            "image response has no data array",
            Some(metadata),
        ));
    };
    if data.is_empty() {
        return Err(response_error(
            status,
            &request_id,
            "image response contains no images",
            Some(metadata),
        ));
    }
    let mut encoded_images = Vec::with_capacity(data.len());
    let mut shape_error = None;
    for item in data {
        match item.as_object_mut() {
            Some(object) => match object.remove("b64_json") {
                Some(Value::String(encoded)) => encoded_images.push(encoded),
                _ => {
                    shape_error.get_or_insert("image item has no base64 payload");
                }
            },
            None => {
                shape_error.get_or_insert("image item is not an object");
            }
        }
    }
    if let Some(message) = shape_error {
        return Err(response_error(status, &request_id, message, Some(metadata)));
    }
    let mut images = Vec::with_capacity(encoded_images.len());
    for encoded in encoded_images {
        let bytes = match STANDARD.decode(encoded) {
            Ok(bytes) => bytes,
            Err(error) => {
                return Err(response_error(
                    status,
                    &request_id,
                    format!("invalid image base64: {error}"),
                    Some(metadata),
                ));
            }
        };
        if bytes.is_empty() {
            return Err(response_error(
                status,
                &request_id,
                "empty image payload",
                Some(metadata),
            ));
        }
        images.push(bytes);
    }
    Ok(ImageResponse {
        status,
        images,
        metadata,
        request_id,
    })
}

fn malformed_body(body: &[u8]) -> Value {
    match std::str::from_utf8(body) {
        Ok(text) => json!({"body_bytes":body.len(),"body":text}),
        Err(_) => json!({"body_bytes":body.len(),"body_base64":STANDARD.encode(body)}),
    }
}

fn response_error(
    status: u16,
    request_id: &Option<String>,
    message: impl Into<String>,
    response: Option<Value>,
) -> MediaError {
    MediaError::Response {
        status,
        request_id: request_id.clone(),
        message: message.into(),
        response,
    }
}
