use std::fmt;

use serde::{Deserialize, Serialize};

use crate::domain::events::EventId;
use crate::domain::events::StreamId;
use crate::domain::research::TargetSnapshotId;
use crate::domain::tools::ToolCallId;

use super::reducer::ArtifactError;

/// A stable Artifact identifier shared by model, research, and storage slices.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct ArtifactId(String);

impl ArtifactId {
    /// Constructs an Artifact reference without loading its content.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Returns the Artifact identifier as persisted.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ArtifactId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// The lowercase hexadecimal SHA-256 identity of durable Blob content.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct BlobId(String);

impl BlobId {
    /// Validates one SHA-256 digest that was produced outside Domain I/O.
    pub fn new(value: impl Into<String>) -> Result<Self, ArtifactError> {
        let value = value.into();
        if value.len() == 64
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
        {
            Ok(Self(value))
        } else {
            Err(ArtifactError::InvalidRecord {
                message: "Blob ID must be a lowercase 64-character SHA-256 digest".to_owned(),
            })
        }
    }

    /// Returns the SHA-256 digest without a storage-path prefix.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BlobId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// The durable semantic scope of an Artifact fact.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ArtifactScope {
    Session {
        session_id: StreamId,
    },
    Target {
        target_snapshot_id: TargetSnapshotId,
    },
}

impl ArtifactScope {
    pub fn target_snapshot_id(&self) -> Option<&TargetSnapshotId> {
        match self {
            Self::Session { .. } => None,
            Self::Target { target_snapshot_id } => Some(target_snapshot_id),
        }
    }

    pub(crate) fn validate(&self) -> Result<(), ArtifactError> {
        match self {
            Self::Session { session_id } => {
                require_nonempty("Artifact session_id", session_id.as_str())
            }
            Self::Target { target_snapshot_id } => {
                require_nonempty("Artifact target_snapshot_id", target_snapshot_id.as_str())
            }
        }
    }
}

/// One provenance-preserving use of a deduplicated content Blob.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRecord {
    pub id: ArtifactId,
    pub blob_id: BlobId,
    pub media_type: String,
    pub size_bytes: u64,
    /// Caller-supplied local provenance label, not Blob identity or content.
    ///
    /// This may be a local absolute path and is never telemetry.
    pub source_path: String,
    pub created_by_event_id: EventId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub produced_by_tool_call_id: Option<ToolCallId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_sample: Option<ProviderArtifactProducer>,
    pub scope: ArtifactScope,
    pub toolchain_fingerprint: String,
    #[serde(default)]
    pub parent_artifact_ids: Vec<ArtifactId>,
    #[serde(default)]
    pub transform: Option<String>,
}

/// The actual completed Provider sample that produced a hosted Artifact.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderArtifactProducer {
    pub request_audit_event_id: EventId,
    pub output_item_id: String,
    /// Digest of the resolved endpoint and authentication binding, never the credential itself.
    pub provider_binding: String,
}

impl ArtifactRecord {
    pub(crate) fn validate(&self) -> Result<(), ArtifactError> {
        require_nonempty("Artifact id", self.id.as_str())?;
        BlobId::new(self.blob_id.as_str().to_owned())?;
        require_nonempty("Artifact media_type", &self.media_type)?;
        require_nonempty("Artifact source_path", &self.source_path)?;
        require_nonempty(
            "Artifact created_by_event_id",
            self.created_by_event_id.as_str(),
        )?;
        match (&self.produced_by_tool_call_id, &self.provider_sample) {
            (Some(call), None) => {
                require_nonempty("Artifact produced_by_tool_call_id", call.as_str())?
            }
            (None, Some(sample)) => {
                require_nonempty(
                    "Artifact request_audit_event_id",
                    sample.request_audit_event_id.as_str(),
                )?;
                require_nonempty("Artifact output_item_id", &sample.output_item_id)?;
                require_nonempty("Artifact provider_binding", &sample.provider_binding)?;
                BlobId::new(sample.provider_binding.clone()).map_err(|_| {
                    ArtifactError::InvalidRecord {
                        message:
                            "Artifact provider_binding must be a lowercase 64-character digest"
                                .to_owned(),
                    }
                })?;
                if !matches!(self.scope, ArtifactScope::Session { .. }) {
                    return Err(ArtifactError::InvalidRecord {
                        message: "provider-produced Artifact must be Session scoped".to_owned(),
                    });
                }
            }
            _ => {
                return Err(ArtifactError::InvalidRecord {
                    message: "Artifact requires exactly one Tool or Provider producer".to_owned(),
                });
            }
        }
        self.scope.validate()?;
        require_nonempty(
            "Artifact toolchain_fingerprint",
            &self.toolchain_fingerprint,
        )?;

        let has_parents = !self.parent_artifact_ids.is_empty();
        match (has_parents, self.transform.as_deref()) {
            (true, Some(transform)) => require_nonempty("Artifact transform", transform)?,
            (true, None) => {
                return Err(ArtifactError::InvalidRecord {
                    message: "derived Artifact requires a transform".to_owned(),
                });
            }
            (false, Some(_)) => {
                return Err(ArtifactError::InvalidRecord {
                    message: "root Artifact must not declare a transform".to_owned(),
                });
            }
            (false, None) => {}
        }

        for (index, parent) in self.parent_artifact_ids.iter().enumerate() {
            require_nonempty("Artifact parent id", parent.as_str())?;
            if parent == &self.id {
                return Err(ArtifactError::InvalidRecord {
                    message: "Artifact cannot be its own parent".to_owned(),
                });
            }
            if self.parent_artifact_ids[..index].contains(parent) {
                return Err(ArtifactError::InvalidRecord {
                    message: format!("Artifact parent `{parent}` is duplicated"),
                });
            }
        }
        Ok(())
    }

    pub(crate) fn is_derived(&self) -> bool {
        !self.parent_artifact_ids.is_empty()
    }
}

fn require_nonempty(label: &str, value: &str) -> Result<(), ArtifactError> {
    if value.trim().is_empty() {
        Err(ArtifactError::InvalidRecord {
            message: format!("{label} must not be empty"),
        })
    } else {
        Ok(())
    }
}
