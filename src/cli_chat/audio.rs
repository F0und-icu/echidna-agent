//! Fixed operator audio intake through the existing Artifact Tool.

use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::json;

use crate::adapters::artifact_store::open_regular_source;
use crate::adapters::media::audio_format;
use crate::adapters::tools::{ToolRegistry, execute_artifact_bytes};
use crate::domain::artifacts::ArtifactId;
use crate::domain::tools::{ExecutionId, ToolCall, ToolCallId, ToolName, ToolResultStatus};
use crate::ports::tool::ToolExecutor;

use super::{ChatError, DurableChatSession, occurred_at};

const MAX_AUDIO_BYTES: u64 = 25 * 1024 * 1024;
static NEXT_AUDIO: AtomicU64 = AtomicU64::new(1);

pub(super) async fn ingest_audio(
    session: &DurableChatSession,
    path: &str,
) -> Result<ArtifactId, ChatError> {
    let path = path.trim();
    if path.is_empty() {
        return Err(audio_error("an audio path is required"));
    }
    let path = Path::new(path);
    let resolved = if path.is_absolute() {
        path.to_path_buf()
    } else {
        session.project.root().join(path)
    };
    let file = open_regular_source(&resolved).map_err(audio_error)?;
    let metadata = file.metadata().map_err(audio_error)?;
    if !metadata.is_file() {
        return Err(audio_error("audio path is not a regular file"));
    }
    if metadata.len() == 0 {
        return Err(audio_error("audio file is empty"));
    }
    if metadata.len() > MAX_AUDIO_BYTES {
        return Err(audio_error(format!(
            "audio file exceeds {MAX_AUDIO_BYTES} bytes"
        )));
    }
    let mut bytes = Vec::new();
    file.take(MAX_AUDIO_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(audio_error)?;
    if bytes.is_empty() {
        return Err(audio_error("audio file is empty"));
    }
    if bytes.len() as u64 > MAX_AUDIO_BYTES {
        return Err(audio_error(format!(
            "audio file exceeds {MAX_AUDIO_BYTES} bytes"
        )));
    }
    let media_type = audio_type(&resolved, &bytes)?;
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(audio_error)?;
    let operation = format!(
        "cli-audio:{}:{}-{}-{}-{}",
        session.session_id.as_str(),
        time.as_secs(),
        time.subsec_nanos(),
        std::process::id(),
        NEXT_AUDIO.fetch_add(1, Ordering::Relaxed)
    );
    let artifact_id = ArtifactId::new(format!("artifact:{operation}"));
    let tools = ToolRegistry::for_agent(
        session.project.root(),
        session.session_id.clone(),
        None,
        false,
    );
    let call = ToolCall::new(
        ToolCallId::new(format!("call:{operation}")),
        ToolName::new("artifact_store"),
        json!({
            "event_id":format!("{operation}:artifact"), "occurred_at":occurred_at().as_str(),
            "artifact_id":artifact_id.as_str(), "source_path":resolved.display().to_string(),
            "media_type":media_type, "toolchain_fingerprint":"echidna:operator-audio:v1"
        }),
    );
    let plan = tools
        .plan(ExecutionId::new(format!("execution:{operation}")), call)
        .map_err(audio_error)?;
    let outcome = execute_artifact_bytes(session.project.root(), plan, &bytes);
    session.record_operator_execution_receipt(&outcome)?;
    if outcome.result.status != ToolResultStatus::Succeeded {
        return Err(audio_error(outcome.result.output));
    }
    Ok(artifact_id)
}

fn audio_type(path: &Path, bytes: &[u8]) -> Result<&'static str, ChatError> {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if audio_format::matches(&extension, bytes)
        && let Some(media_type) = audio_format::media_type(&extension)
    {
        return Ok(media_type);
    }
    Err(audio_error(
        "audio format is unsupported or its file content does not match its extension",
    ))
}

fn audio_error(error: impl ToString) -> ChatError {
    ChatError::AudioIntake {
        message: error.to_string(),
    }
}
