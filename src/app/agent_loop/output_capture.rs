//! Fixed pre-Receipt Blob publication. Never converts persistence into Tool failure.

use super::{AgentLoop, AgentLoopError};
use crate::domain::artifacts::BlobId;
use crate::domain::tools::{
    MAX_CAPTURE_STREAM_BYTES, OutputCapture, PendingOutputCapture, ToolExecutionOutcome,
    ToolResult, supports_result_preview, validate_captures,
};
use crate::ports::{artifact::ArtifactStore, model::ModelProvider, tool::ToolExecutor};

pub(super) type OutputPublisher<'a> = dyn Fn(&[u8]) -> Result<BlobId, AgentLoopError> + 'a;

impl<'provider, 'tools, Provider: ModelProvider + ?Sized, Tools: ToolExecutor + ?Sized>
    AgentLoop<'provider, 'tools, Provider, Tools>
{
    /// Uses the configured project's existing Blob Port before any Receipt.
    pub fn with_output_store<S>(mut self, store: S) -> Self
    where
        S: ArtifactStore + 'tools,
        S::Error: std::fmt::Display,
    {
        self.output_publisher = Some(Box::new(move |bytes| {
            let blob = store.publish_bytes(bytes).map_err(|error| {
                AgentLoopError::ToolOutputPublication {
                    message: error.to_string(),
                }
            })?;
            if blob.size_bytes != bytes.len() as u64 {
                return Err(AgentLoopError::ToolOutputPublication {
                    message: "published size mismatch".to_owned(),
                });
            }
            Ok(blob.blob_id)
        }));
        self
    }
}

pub(super) fn publish_outcome(
    publisher: Option<&OutputPublisher<'_>>,
    outcome: &mut ToolExecutionOutcome,
) -> Result<(), AgentLoopError> {
    if outcome.pending_captures.is_empty() {
        outcome.receipt.validate_output_captures(&outcome.result)?;
        return Ok(());
    }
    if !outcome.receipt.output_captures.is_empty()
        || outcome.result.output.get("output_captures").is_some()
    {
        return Err(AgentLoopError::ToolOutputPublication {
            message: "capture references already assigned".to_owned(),
        });
    }
    let publisher = publisher.ok_or_else(|| AgentLoopError::ToolOutputPublication {
        message: "process capture requires an ArtifactStore; no Receipt or resampling performed"
            .to_owned(),
    })?;
    let captures = publish_captures(publisher, &outcome.pending_captures)?;
    let output = outcome.result.output.as_object_mut().ok_or_else(|| {
        AgentLoopError::ToolOutputPublication {
            message: "capture result must be an object".to_owned(),
        }
    })?;
    output.insert(
        "output_captures".to_owned(),
        serde_json::to_value(&captures).expect("typed capture serialization"),
    );
    outcome.receipt.output_captures = captures;
    outcome.pending_captures.clear();
    outcome.receipt.validate_output_captures(&outcome.result)?;
    Ok(())
}

pub(super) fn publish_captures(
    publish: &OutputPublisher<'_>,
    pending: &[PendingOutputCapture],
) -> Result<Vec<OutputCapture>, AgentLoopError> {
    let mut captures = Vec::with_capacity(pending.len());
    for capture in pending {
        captures.push(capture.published(publish(&capture.bytes)?));
    }
    validate_captures(&captures)?;
    Ok(captures)
}

/// Publish the entire adapter result before checkpointing the bounded reply.
/// The original can itself contain a truncated read. Never describe a partial
/// file as a full read or a JSON prefix as a complete MCP reply.
pub(super) fn bound_result(
    publish: &OutputPublisher<'_>,
    result: &mut ToolResult,
    bytes: usize,
) -> Result<(), AgentLoopError> {
    if !supports_result_preview(result.tool_name.as_str()) {
        return Ok(());
    }
    let original = serde_json::to_string(&result.output).expect("Tool output is JSON");
    if original.len() <= bytes {
        return Ok(());
    }
    let blobs = original
        .as_bytes()
        .chunks(MAX_CAPTURE_STREAM_BYTES)
        .map(publish)
        .collect::<Result<Vec<_>, _>>()?;
    let mut view = serde_json::json!({
        "truncated": true, "result_blobs": blobs, "read_with": "read_output",
        "preview": ""
    });
    if let Some(failure) = result.output.get("failure") {
        view["failure"] = failure.clone();
    }
    // JSON text is already escaped. Nesting it in a string can at most
    // double its byte length. References and failure facts stay intact.
    let metadata = serde_json::to_vec(&view)
        .expect("typed result preview")
        .len();
    let end = original.floor_char_boundary(bytes.saturating_sub(metadata) / 2);
    view["preview"] = original[..end].into();
    result.output = view;
    Ok(())
}
