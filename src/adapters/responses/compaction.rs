//! The server owns the contents of a compaction item. Persist the whole
//! item, and check its originating deployment before any subsequent send.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{MAX_OPAQUE_CONTINUATION_ITEM_BYTES, request_encoding_error, response::protocol_error};
use crate::adapters::artifact_store::LocalArtifactStore;
use crate::domain::model::ProviderCheckpoint;
use crate::ports::artifact::ArtifactStore;
use crate::ports::model::ModelProviderError;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    binding: String,
    item: Value,
}

fn storage_error(error: impl ToString) -> ModelProviderError {
    ModelProviderError::CheckpointStorage {
        message: error.to_string(),
    }
}

#[derive(Clone, Default)]
pub(super) struct Delivery {
    pub(super) target: Option<Arc<LocalArtifactStore>>,
    expected: Option<String>,
}

impl Delivery {
    pub(super) fn replay(
        &mut self,
        store: &LocalArtifactStore,
        reference: &ProviderCheckpoint,
    ) -> Result<Value, ModelProviderError> {
        if self.expected.is_some() {
            return Err(request_encoding_error(
                "only one provider checkpoint can replace a window",
            ));
        }
        let bytes = store
            .read_blob(&reference.blob_id)
            .map_err(|error| storage_error(format!("cannot read provider checkpoint: {error}")))?;
        let saved: Saved = serde_json::from_slice(&bytes).map_err(storage_error)?;
        if item_bytes(&saved.item).map_err(storage_error)? != reference.encoded_bytes {
            return Err(storage_error(
                "provider checkpoint length differs from the planned input",
            ));
        }
        self.expected = Some(saved.binding);
        Ok(saved.item)
    }

    pub(super) fn bind(
        self,
        endpoint: &str,
        model: &str,
        credential: &super::StreamCredential,
    ) -> Result<Option<Receiver>, ModelProviderError> {
        if self.expected.is_none() && self.target.is_none() {
            return Ok(None);
        }
        let mut hasher = blake3::Hasher::new();
        hasher.update(endpoint.as_bytes());
        hasher.update(&[0]);
        hasher.update(model.as_bytes());
        // Subscription access tokens rotate. The account stays the same.
        match &credential.account_id {
            Some(account) => hasher.update(b"\0account\0").update(account.as_bytes()),
            None => hasher
                .update(b"\0key\0")
                .update(credential.authorization.as_bytes()),
        };
        let binding = hasher.finalize().to_hex().to_string();
        if self.expected.is_some_and(|expected| expected != binding) {
            return Err(request_encoding_error(
                "provider checkpoint belongs to another endpoint, account or model. Resume with the original configuration.",
            ));
        }
        Ok(self.target.map(|store| Receiver {
            store,
            binding,
            staged: None,
        }))
    }
}

fn item_bytes(item: &Value) -> Result<u32, ModelProviderError> {
    if item["type"] != "compaction"
        || item
            .get("status")
            .is_some_and(|status| status != "completed")
        || item["encrypted_content"]
            .as_str()
            .is_none_or(|value| value.trim().is_empty())
    {
        return Err(protocol_error(
            "expected a completed compaction item with non-empty encrypted_content",
        ));
    }
    let length = serde_json::to_vec(item)
        .map_err(request_encoding_error)?
        .len();
    if length > MAX_OPAQUE_CONTINUATION_ITEM_BYTES {
        return Err(protocol_error(
            "provider checkpoint exceeds the opaque item limit",
        ));
    }
    Ok(length as u32)
}

pub(super) struct Receiver {
    store: Arc<LocalArtifactStore>,
    binding: String,
    staged: Option<(Option<usize>, Value)>,
}

impl Receiver {
    pub(super) fn stage(
        &mut self,
        index: Option<usize>,
        item: Value,
    ) -> Result<(), ModelProviderError> {
        if self.staged.is_some() {
            return Err(protocol_error(
                "multiple provider checkpoints in one response",
            ));
        }
        self.staged = Some((index, item));
        Ok(())
    }

    pub(super) fn finish(
        self,
        output: Option<&[Value]>,
        mut other_indices: impl Iterator<Item = usize>,
    ) -> Result<ProviderCheckpoint, ModelProviderError> {
        let missing = || {
            protocol_error(
                "provider did not return a compaction item for the explicit trigger. Use text compaction if this model does not support provider checkpoints.",
            )
        };
        let item = match output {
            Some(output) => {
                let mut items = output
                    .iter()
                    .enumerate()
                    .filter(|(_, item)| item["type"] == "compaction");
                let (index, item) = items.next().ok_or_else(missing)?;
                if items.next().is_some()
                    || self.staged.is_some_and(|(prior, done)| {
                        prior.is_some_and(|i| i != index) || done != *item
                    })
                {
                    return Err(protocol_error(
                        "completed response conflicts with the single staged provider checkpoint",
                    ));
                }
                item.clone()
            }
            None => {
                let (index, item) = self.staged.ok_or_else(missing)?;
                if let Some(index) = index
                    && other_indices.any(|other| other == index)
                {
                    return Err(protocol_error(
                        "provider checkpoint shares an output index with another completed item",
                    ));
                }
                item
            }
        };
        let encoded_bytes = item_bytes(&item)?;
        let bytes = serde_json::to_vec(&Saved {
            binding: self.binding,
            item,
        })
        .map_err(storage_error)?;
        let stored = self
            .store
            .publish_bytes(&bytes)
            .map_err(|error| storage_error(format!("cannot store provider checkpoint: {error}")))?;
        Ok(ProviderCheckpoint {
            blob_id: stored.blob_id,
            encoded_bytes,
        })
    }
}
