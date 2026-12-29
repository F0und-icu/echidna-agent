//! Explicit whole-Session deletion under the existing Project leases.

use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::adapters::project_event_store::{
    Project, ProjectEventStoreError, ProjectEventStream, read_session_events_file,
};
use crate::domain::events::{EventEnvelope, StreamId};
use crate::domain::project_stream::ProjectStreamReducer;
use crate::domain::research::{ExecutionReceiptId, ResearchEvent, ResearchReferenceCatalog};
use crate::domain::session::{SessionEvent, SessionReducer};
use crate::{CliError, discover_current_project, print_json};

#[derive(Debug, Serialize)]
struct Blocker {
    kind: &'static str,
    source: String,
    reference: String,
}

type StagedPeerEvents = Vec<(StreamId, Vec<EventEnvelope<serde_json::Value>>)>;

#[derive(Serialize)]
struct Report<'a> {
    command: &'static str,
    schema_version: u16,
    session_id: &'a str,
    status: &'static str,
    pending: bool,
    blockers: Vec<Blocker>,
}

fn error(message: impl std::fmt::Display) -> CliError {
    CliError::SessionOperation {
        message: message.to_string(),
    }
}

pub(crate) fn reset(confirmed: &Path) -> Result<(), CliError> {
    let project = discover_current_project()?;
    if confirmed != project.root() {
        return Err(error(
            "Confirm reset with the exact canonical Project root.",
        ));
    }
    let (_root, control) = project.pin_deletion_control()?;
    let _runtime = project.acquire_chat_runtime_lease_in(&control, false)?;
    let _writer = project.open_writer_in(&control)?;
    super::delete_fs::reset_history(&control).map_err(error)?;
    print_json(&serde_json::json!({
        "command": "session reset",
        "schema_version": 1,
        "project_root": project.root(),
        "status": "reset"
    }))
}

pub(crate) fn delete(requested: &str, check: bool) -> Result<(), CliError> {
    if !cfg!(any(
        target_vendor = "apple",
        target_os = "linux",
        target_os = "android"
    )) {
        return Err(error(
            "Session deletion requires exclusive directory rename support",
        ));
    }
    let project = discover_current_project()?;
    let id = StreamId::new(requested);
    let source = project.stream_path(&ProjectEventStream::Session(id.clone()))?;
    let stage_name = format!(
        ".web-session-delete-{:x}",
        Sha256::digest(requested.as_bytes())
    );
    let (_root, control) = project.pin_deletion_control()?;
    let leases = project
        .acquire_chat_runtime_lease_in(&control, true)
        .and_then(|runtime| {
            project
                .open_writer_in(&control)
                .map(|writer| (runtime, writer))
        });
    let (_runtime, _writer) = match leases {
        Ok(leases) => leases,
        Err(
            cause @ (ProjectEventStoreError::ChatRuntimeLocked { .. }
            | ProjectEventStoreError::WriterLocked { .. }),
        ) => {
            let pending = child(&control, &stage_name, true)?.is_some();
            return report(
                requested,
                "blocked",
                pending,
                vec![Blocker {
                    kind: "project_busy",
                    source: "Project".into(),
                    reference: cause.to_string(),
                }],
            );
        }
        Err(cause) => return Err(cause.into()),
    };
    let sessions = project.open_sessions_in(&control)?;

    let paths = super::delete_fs::PinnedDeletion::open(control, sessions, requested, &stage_name)
        .map_err(error)?;
    let pending = paths.pending();
    let exists = paths.exists();
    let event_file = paths.event_file().map_err(error)?;
    let mut event_revision = None;
    let events = if let Some(file) = &event_file {
        // JSONL drivers lock this same stream before their first append.
        // Keep the pinned descriptor locked through validation and removal.
        match file.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                return report(
                    requested,
                    "blocked",
                    pending,
                    vec![Blocker {
                        kind: "active_session",
                        source: format!("session:{requested}"),
                        reference: "Close the active Chat driver before deleting this Session."
                            .into(),
                    }],
                );
            }
            Err(fs::TryLockError::Error(cause)) => return Err(error(cause)),
        }
        let before =
            crate::adapters::file_revision::FileRevision::of(&file.metadata().map_err(error)?)
                .map_err(error)?;
        let events = read_session_events_file(file.try_clone().map_err(error)?, &source, &id)?;
        let after =
            crate::adapters::file_revision::FileRevision::of(&file.metadata().map_err(error)?)
                .map_err(error)?;
        if before != after {
            return Err(error("Session changed while checking deletion references"));
        }
        event_revision = Some(before);
        Some(events)
    } else {
        None
    };
    let blockers = match &events {
        Some(events) => find_blockers(&project, &paths, &id, events)?,
        None => Vec::new(),
    };
    let status = if !blockers.is_empty() {
        "blocked"
    } else if check {
        if exists { "eligible" } else { "already_absent" }
    } else if !exists {
        "already_absent"
    } else {
        "deleted"
    };
    if status == "deleted" {
        if let Some(file) = &event_file
            && event_revision.as_ref()
                != Some(
                    &crate::adapters::file_revision::FileRevision::of(
                        &file.metadata().map_err(error)?,
                    )
                    .map_err(error)?,
                )
        {
            return Err(error(
                "Session changed while checking deletion dependencies",
            ));
        }
        paths
            .remove(event_file.as_ref(), event_revision.as_ref())
            .map_err(error)?;
    }
    if !check && matches!(status, "deleted" | "already_absent") {
        crate::adapters::capabilities::forget_session(&project, requested).map_err(error)?;
    }
    report(requested, status, pending, blockers)
}

fn report(
    requested: &str,
    status: &'static str,
    pending: bool,
    blockers: Vec<Blocker>,
) -> Result<(), CliError> {
    print_json(&Report {
        command: "session delete",
        schema_version: 1,
        session_id: requested,
        status,
        pending,
        blockers,
    })?;
    if status == "blocked" {
        Err(error(
            "Session deletion is blocked. See the reported blockers.",
        ))
    } else {
        Ok(())
    }
}

fn child(parent: &fs::File, name: &str, directory: bool) -> Result<Option<fs::File>, CliError> {
    let file = super::delete_fs::open_child(parent, name, directory).map_err(error)?;
    if !directory
        && let Some(file) = &file
        && !file.metadata().map_err(error)?.is_file()
    {
        return Err(error(format!("{name} is not a regular file")));
    }
    Ok(file)
}

fn required(parent: &fs::File, name: &str, directory: bool) -> Result<fs::File, CliError> {
    child(parent, name, directory)?.ok_or_else(|| error(format!("missing {name}")))
}

fn names(parent: &fs::File) -> Result<Vec<String>, CliError> {
    super::delete_fs::names(parent)
        .map_err(error)?
        .into_iter()
        .map(|value| {
            value
                .into_string()
                .map_err(|value| error(format!("non-UTF8 entry: {value:?}")))
        })
        .collect()
}

fn ensure_entries(parent: &fs::File, allowed: &[&str]) -> Result<(), CliError> {
    for name in names(parent)? {
        if !allowed.contains(&name.as_str()) {
            return Err(error(format!("unexpected entry {name}")));
        }
    }
    Ok(())
}

fn find_blockers(
    project: &Project,
    paths: &super::delete_fs::PinnedDeletion,
    target: &StreamId,
    events: &[EventEnvelope<serde_json::Value>],
) -> Result<Vec<Blocker>, CliError> {
    let state = SessionReducer
        .reduce(events.iter().cloned())
        .map_err(error)?;
    if state.stream_id().is_none() {
        return Err(error("Session has no durable lifecycle Event"));
    }
    let event_ids = events
        .iter()
        .map(|event| event.event_id.as_str().to_owned())
        .collect::<BTreeSet<_>>();
    let receipt_ids = state
        .execution_receipts()
        .iter()
        .map(|record| record.event_id.as_str().to_owned())
        .collect::<BTreeSet<_>>();
    let mut catalog = ResearchReferenceCatalog::default();
    for record in state.execution_receipts() {
        catalog
            .insert_execution_receipt(
                ExecutionReceiptId::new(record.event_id.as_str()),
                record.receipt.clone(),
            )
            .map_err(error)?;
    }
    let mut blockers = Vec::new();
    let ordinary = names(paths.sessions())?
        .into_iter()
        .map(StreamId::new)
        .collect::<Vec<_>>();
    let mut ids = ordinary
        .iter()
        .map(|id| id.as_str().to_owned())
        .collect::<BTreeSet<_>>();
    let staged = staged_peers(project, paths, target)?;
    for (peer, _) in &staged {
        if !ids.insert(peer.as_str().to_owned()) {
            return Err(error(format!(
                "Session `{peer}` and staged deletion both exist"
            )));
        }
    }
    let peers = ordinary
        .into_iter()
        .filter(|peer| peer != target)
        .map(|peer| {
            let events = project.read_session_in(paths.sessions(), &peer)?;
            Ok::<_, CliError>((peer, events))
        })
        .chain(staged.into_iter().map(Ok));
    for peer in peers {
        let (peer, peer_events) = peer?;
        let peer_state = SessionReducer
            .reduce(peer_events.iter().cloned())
            .map_err(error)?;
        for record in peer_state.execution_receipts() {
            catalog
                .insert_execution_receipt(
                    ExecutionReceiptId::new(record.event_id.as_str()),
                    record.receipt.clone(),
                )
                .map_err(error)?;
        }
        for envelope in peer_events {
            let source = format!("session:{}:{}", peer.as_str(), envelope.event_id.as_str());
            match SessionEvent::decode(&envelope.event_type, &envelope.payload).map_err(error)? {
                SessionEvent::StartedWithAgent { binding, .. }
                | SessionEvent::AgentDefinitionApplied { binding, .. }
                | SessionEvent::AgentDefinitionAppliedAtCheckpoint { binding, .. } => {
                    definition_blockers(
                        binding.definition(),
                        target,
                        &event_ids,
                        &source,
                        &mut blockers,
                    );
                }
                SessionEvent::CompactionCreated { compaction } => {
                    let summary = compaction.summary();
                    if let Some(spine) = summary.evidence_spine() {
                        for id in spine.execution_receipt_refs() {
                            if receipt_ids.contains(id.as_str()) {
                                blockers.push(Blocker {
                                    kind: "summary_receipt",
                                    source: source.clone(),
                                    reference: id.as_str().to_owned(),
                                });
                            }
                        }
                    }
                    if let Some(refs) = summary.task_references()
                        && refs.source().stream_id().as_str()
                            == format!("session:{}", target.as_str())
                    {
                        blockers.push(Blocker {
                            kind: "summary_source",
                            source: source.clone(),
                            reference: refs.source().stream_id().as_str().to_owned(),
                        });
                    }
                }
                _ => {}
            }
        }
    }
    let research = project.read_research_in(paths.control())?;
    ProjectStreamReducer
        .reduce(research.iter().cloned(), &catalog)
        .map_err(error)?;
    for envelope in research {
        if envelope.event_type.as_str() == "StreamRecovered" {
            continue;
        }
        let event =
            ResearchEvent::decode(envelope.event_type.as_str(), envelope.payload).map_err(error)?;
        let source = format!("research:{}", envelope.event_id.as_str());
        let kind = if matches!(event, ResearchEvent::ExperimentRecorded { .. }) {
            "experiment_receipt"
        } else {
            "research_evidence"
        };
        for id in event.execution_receipt_references() {
            if receipt_ids.contains(id.as_str()) {
                blockers.push(Blocker {
                    kind,
                    source: source.clone(),
                    reference: id.as_str().to_owned(),
                });
            }
        }
    }
    evolution_blockers(paths.control(), target, &event_ids, &mut blockers)?;
    Ok(blockers)
}

fn staged_peers(
    project: &Project,
    paths: &super::delete_fs::PinnedDeletion,
    target: &StreamId,
) -> Result<StagedPeerEvents, CliError> {
    let mut peers = Vec::new();
    let own = format!(
        ".web-session-delete-{:x}",
        Sha256::digest(target.as_str().as_bytes())
    );
    for name in names(paths.control())? {
        if !name.starts_with(".web-session-delete-") || name == own {
            continue;
        }
        let stage = required(paths.control(), &name, true)?;
        ensure_entries(&stage, &["session"])?;
        let Some(session) = child(&stage, "session", true)? else {
            continue;
        };
        super::delete_fs::session_entries(&session).map_err(error)?;
        let Some(mut file) = child(&session, "events.jsonl", false)? else {
            continue;
        };
        let mut first = String::new();
        BufReader::new(file.try_clone().map_err(error)?)
            .read_line(&mut first)
            .map_err(error)?;
        let envelope: serde_json::Value = serde_json::from_str(&first).map_err(error)?;
        let session_id = envelope
            .get("stream_id")
            .and_then(|value| value.as_str())
            .and_then(|value| value.strip_prefix("session:"))
            .ok_or_else(|| error(format!("invalid staged Session identity {name}")))?;
        let peer = StreamId::new(session_id);
        project.stream_path(&ProjectEventStream::Session(peer.clone()))?;
        if name
            != format!(
                ".web-session-delete-{:x}",
                Sha256::digest(session_id.as_bytes())
            )
        {
            return Err(error(format!(
                "staged Session identity does not match {name}"
            )));
        }
        file.seek(SeekFrom::Start(0)).map_err(error)?;
        peers.push((
            peer.clone(),
            read_session_events_file(file, Path::new(&name), &peer)?,
        ));
    }
    Ok(peers)
}

fn definition_blockers(
    definition: &crate::domain::agent_definition::AgentDefinition,
    target: &StreamId,
    events: &BTreeSet<String>,
    source: &str,
    blockers: &mut Vec<Blocker>,
) {
    if let Some(state) = definition.rsi().and_then(|rsi| rsi.state.as_ref()) {
        for script in &state.tools {
            if &script.test_session_id == target {
                blockers.push(Blocker {
                    kind: "rsi_script",
                    source: source.to_owned(),
                    reference: script.test_receipt_event_id.as_str().to_owned(),
                });
            }
        }
        for experience in &state.experiences {
            for id in &experience.references {
                if events.contains(id.as_str()) {
                    blockers.push(Blocker {
                        kind: "rsi_experience",
                        source: source.to_owned(),
                        reference: id.as_str().to_owned(),
                    });
                }
            }
        }
    }
}

fn evolution_blockers(
    control: &fs::File,
    target: &StreamId,
    events: &BTreeSet<String>,
    blockers: &mut Vec<Blocker>,
) -> Result<(), CliError> {
    let Some(root) = child(control, "evolution", true)? else {
        return Ok(());
    };
    for agent_name in names(&root)? {
        let agent = required(&root, &agent_name, true)?;
        if let Some(revisions) = child(&agent, "revisions", true)? {
            for filename in names(&revisions)? {
                let digest = filename
                    .strip_suffix(".json")
                    .ok_or_else(|| error(format!("invalid RSI revision filename {filename}")))?;
                if !crate::domain::agent_evolution::is_digest(digest) {
                    return Err(error(format!("invalid RSI revision filename {filename}")));
                }
                let bytes = read_bounded(&revisions, &filename, 1024 * 1024)?;
                let definition: crate::domain::agent_definition::AgentDefinition =
                    serde_json::from_slice(&bytes).map_err(error)?;
                definition.validate().map_err(error)?;
                if definition.id().as_str() != agent_name || definition.digest().as_str() != digest
                {
                    return Err(error(format!("invalid RSI revision identity {filename}")));
                }
                definition_blockers(
                    &definition,
                    target,
                    events,
                    &format!("evolution:{agent_name}:{digest}"),
                    blockers,
                );
            }
        }
        if let Some(pending) = child(&agent, "pending", true)? {
            for filename in names(&pending)? {
                let candidate: crate::domain::agent_evolution::EvolutionCandidate =
                    serde_json::from_slice(&read_bounded(&pending, &filename, 320 * 1024)?)
                        .map_err(error)?;
                let expected = crate::domain::agent_evolution::pending_relative(
                    &agent_name,
                    &candidate.session_id,
                );
                if candidate.schema_version != 1
                    || candidate.agent_id != agent_name
                    || Path::new(&expected)
                        .file_name()
                        .and_then(|value| value.to_str())
                        != Some(filename.as_str())
                {
                    return Err(error(format!("invalid RSI pending identity {filename}")));
                }
                if candidate.session_id == target.as_str() {
                    blockers.push(Blocker {
                        kind: "rsi_pending",
                        source: format!("evolution:{agent_name}:pending"),
                        reference: candidate.session_id.clone(),
                    });
                }
                if let Some(experience) = candidate.experience {
                    for id in experience.references {
                        if events.contains(id.as_str()) {
                            blockers.push(Blocker {
                                kind: "rsi_pending_experience",
                                source: format!("evolution:{agent_name}:pending"),
                                reference: id.as_str().to_owned(),
                            });
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn read_bounded(parent: &fs::File, name: &str, maximum: u64) -> Result<Vec<u8>, CliError> {
    let file = required(parent, name, false)?;
    let mut bytes = Vec::new();
    file.take(maximum + 1)
        .read_to_end(&mut bytes)
        .map_err(error)?;
    if bytes.len() as u64 > maximum {
        return Err(error(format!("{name} exceeds {maximum} bytes")));
    }
    Ok(bytes)
}
