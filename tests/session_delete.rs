//! Isolated on-disk deletion through the public Native CLI.
#[path = "support/provider_config.rs"]
mod provider_config;
mod support;

use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::process::Command;
use std::process::Stdio;

use echidna::adapters::project_event_store::{Project, ProjectEventStream};
use echidna::domain::artifacts::{
    ArtifactEvent, ArtifactId, ArtifactRecord, ArtifactScope, BlobId,
};
use echidna::domain::context::{ProviderSessionId, ProviderSessionRef, ProviderSessionRole};
use echidna::domain::events::{
    EventEnvelope, EventId, EventSequence, EventType, OccurredAt, StreamId,
};
use echidna::domain::memory::{MemoryEvent, MemoryPath, MemoryRevision, MemoryScope};
use echidna::domain::research::{
    CapsuleId, ExecutionReceiptId, ExperimentCapsuleDraft, ExperimentDraft, ExperimentId,
    ExperimentRecord, ExperimentResult, HypothesisDraft, HypothesisId, HypothesisRecord,
    HypothesisStatus, ResearchEvent, TargetKind, TargetSnapshotDraft, TargetSnapshotId,
    TargetSnapshotRecord,
};
use echidna::domain::session::{
    CompactionValidationContext, EvidenceSpine, NarrativeSummary, ResearchStreamIdentity,
    SessionEvent, SessionReducer, SessionSummaryDraft,
};
use echidna::domain::tools::{ExecutionId, ExecutionReceipt, ToolCallId, ToolResultStatus};
use echidna::ports::{EventSink, EventSource};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use support::TemporaryDirectory;

fn session(project: &Project, id: &str, receipt: bool) {
    let stream = StreamId::new(id);
    let mut writer = project.open_writer().unwrap();
    let mut store = writer.open_session(stream.clone(), None).unwrap();
    let mut events = vec![SessionEvent::Started {
        primary_provider_session: ProviderSessionRef {
            id: ProviderSessionId::new(format!("provider-{id}")),
            role: ProviderSessionRole::Primary,
            generation: 1,
        },
    }];
    if receipt {
        events.push(SessionEvent::ExecutionReceiptRecorded {
            receipt: ExecutionReceipt {
                execution_id: ExecutionId::new("target-execution"),
                plan_fingerprint: "plan".into(),
                resolved_tool_plan_fingerprint: None,
                status: ToolResultStatus::Succeeded,
                exit_reason: None,
                output_artifact_ids: vec![],
                output_captures: vec![],
                environment_change: None,
                rerun_reason: None,
                cache_source: None,
                cache_validation: None,
                file_mutations: vec![],
            },
        });
    }
    for (n, event) in events.into_iter().enumerate() {
        let id = if n == 1 {
            "target-receipt".to_owned()
        } else {
            format!("{id}-start")
        };
        let envelope = event
            .into_envelope(
                EventId::new(id),
                ProjectEventStream::Session(stream.clone()).stream_id(),
                store.next_sequence().unwrap(),
                OccurredAt::new("2026-10-26T00:00:00Z"),
            )
            .unwrap();
        store.append_event(&envelope).unwrap();
    }
}

fn research(project: &Project, with_receipt: bool) {
    let snapshot = TargetSnapshotRecord::from_draft(TargetSnapshotDraft {
        id: TargetSnapshotId::new("snapshot"),
        target_id: "fixture.target".into(),
        kind: TargetKind::Source,
        locator: "fixture".into(),
        version: "1".into(),
        build_id: "build".into(),
        target_artifact_ids: vec![],
        environment_fingerprint: "env".into(),
        device_fingerprint: "device".into(),
        captured_at: "2026-10-26T00:00:00Z".into(),
        notes: String::new(),
    })
    .unwrap();
    let hypothesis = HypothesisRecord::from_draft(HypothesisDraft {
        id: HypothesisId::new("hypothesis"),
        title: "hypothesis".into(),
        target_id: "fixture.target".into(),
        attack_surface: "surface".into(),
        vulnerability_class: "class".into(),
        entry_point: "entry".into(),
        sensitive_sink: "sink".into(),
        rationale: "reason".into(),
        status: HypothesisStatus::Active,
        priority: 1,
        evidence_links: vec![],
        last_action: None,
        next_action: None,
    })
    .unwrap();
    let mut values = vec![
        ResearchEvent::Memory(MemoryEvent::Changed(MemoryRevision {
            scope: MemoryScope::Project,
            path: MemoryPath::parse("decisions.md").unwrap(),
            old_hash: None,
            new_hash: Some("a".repeat(64)),
            old_blob_id: None,
            new_blob_id: Some(BlobId::new("b".repeat(64)).unwrap()),
            diff_blob_id: Some(BlobId::new("c".repeat(64)).unwrap()),
        })),
        ResearchEvent::TargetSnapshotRecorded(snapshot),
        ResearchEvent::HypothesisRecorded {
            record: hypothesis,
            keep_independent: false,
        },
    ];
    if with_receipt {
        let (experiment, capsule) = ExperimentRecord::from_drafts(
            ExperimentDraft {
                id: ExperimentId::new("experiment"),
                hypothesis_id: HypothesisId::new("hypothesis"),
                target_snapshot_id: TargetSnapshotId::new("snapshot"),
                capsule_id: CapsuleId::new("capsule"),
                goal: "bind receipt".into(),
                result: ExperimentResult::Pending,
                artifact_refs: vec![],
                notes: String::new(),
            },
            ExperimentCapsuleDraft {
                id: CapsuleId::new("capsule"),
                experiment_id: ExperimentId::new("experiment"),
                target_snapshot_id: TargetSnapshotId::new("snapshot"),
                action: "run fixture".into(),
                arguments: json!({}),
                tool_version: "v1".into(),
                execution_ids: vec![ExecutionId::new("target-execution")],
                input_artifact_ids: vec![],
                environment_delta: String::new(),
                account_prerequisites: vec![],
                toolchain_fingerprint: "toolchain".into(),
                execution_receipt_ids: vec![ExecutionReceiptId::new("target-receipt")],
                output_artifact_ids: vec![],
            },
        )
        .unwrap();
        values.push(ResearchEvent::ExperimentRecorded {
            experiment,
            capsule: Box::new(capsule),
            rerun_reason: None,
        });
    }
    let mut writer = project.open_writer().unwrap();
    let mut store = writer.open_research(None).unwrap();
    for (n, event) in values.into_iter().enumerate() {
        let envelope = EventEnvelope::current(
            EventId::new(format!("research-{n}")),
            ProjectEventStream::Research.stream_id(),
            store.next_sequence().unwrap(),
            OccurredAt::new("2026-10-26T00:00:00Z"),
            EventType::new(event.event_type().as_str()),
            event.encode_payload().unwrap(),
        );
        store.append_event(&envelope).unwrap();
    }
}

fn shared_session_artifact(
    project: &Project,
    target: &str,
    peer: &str,
) -> (std::path::PathBuf, Vec<u8>) {
    let bytes = b"shared artifact bytes";
    let blob_id = BlobId::new(format!("{:x}", Sha256::digest(bytes))).unwrap();
    let blob_path = project
        .root()
        .join(".echidna/artifacts/blobs/sha256")
        .join(blob_id.as_str());
    fs::create_dir_all(blob_path.parent().unwrap()).unwrap();
    fs::write(&blob_path, bytes).unwrap();

    let mut writer = project.open_writer().unwrap();
    let mut store = writer.open_research(None).unwrap();
    for (artifact_id, event_id, session_id) in [
        ("artifact-target", "artifact-event-target", target),
        ("artifact-peer", "artifact-event-peer", peer),
    ] {
        let event = ResearchEvent::Artifact(ArtifactEvent::Created(ArtifactRecord {
            id: ArtifactId::new(artifact_id),
            blob_id: blob_id.clone(),
            media_type: "application/octet-stream".into(),
            size_bytes: bytes.len() as u64,
            source_path: format!("fixture/{artifact_id}.bin"),
            created_by_event_id: EventId::new(event_id),
            produced_by_tool_call_id: Some(ToolCallId::new(format!("call-{artifact_id}"))),
            provider_sample: None,
            scope: ArtifactScope::Session {
                session_id: StreamId::new(session_id),
            },
            toolchain_fingerprint: "fixture-toolchain".into(),
            parent_artifact_ids: vec![],
            transform: None,
        }));
        let envelope = EventEnvelope::current(
            EventId::new(event_id),
            ProjectEventStream::Research.stream_id(),
            store.next_sequence().unwrap(),
            OccurredAt::new("2026-10-26T00:02:00Z"),
            EventType::new(event.event_type().as_str()),
            event.encode_payload().unwrap(),
        );
        store.append_event(&envelope).unwrap();
    }
    (blob_path, bytes.to_vec())
}

fn run(root: &std::path::Path, id: &str, check: bool) -> (std::process::Output, Option<Value>) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_echidna"));
    cmd.current_dir(root).args(["session", "delete", id]);
    if check {
        cmd.arg("--check");
    }
    let output = cmd.output().unwrap();
    let json = serde_json::from_slice(&output.stdout).ok();
    (output, json)
}

fn stage(root: &std::path::Path, id: &str) -> std::path::PathBuf {
    root.join(".echidna").join(format!(
        ".web-session-delete-{:x}",
        Sha256::digest(id.as_bytes())
    ))
}

#[test]
fn deletes_exact_session_with_unrelated_research_and_is_idempotent() {
    let root = TemporaryDirectory::new("delete-unrelated-research");
    let project = Project::initialize(root.path()).unwrap();
    session(&project, "target", true);
    session(&project, "peer", false);
    research(&project, false);
    let source = root.path().join(".echidna/sessions/target/events.jsonl");
    let peer = root.path().join(".echidna/sessions/peer/events.jsonl");
    let local = source.with_file_name("mcp.json");
    let shared = root.path().join(".echidna/mcp.json");
    let registrations = br#"{"version":1,"applied":{},"pending":{}}"#;
    fs::write(&local, registrations).unwrap();
    fs::write(&shared, registrations).unwrap();
    let peer_bytes = fs::read(&peer).unwrap();
    let project_path = root.path().join(".echidna/research.jsonl");
    let project_bytes = fs::read(&project_path).unwrap();
    let (out, value) = run(root.path(), "target", true);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(value.unwrap()["status"], "eligible");
    assert!(source.exists());
    assert_eq!(fs::read(&local).unwrap(), registrations);
    let (out, value) = run(root.path(), "target", false);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(value.unwrap()["status"], "deleted");
    assert!(!source.exists());
    assert!(!local.exists());
    assert_eq!(fs::read(shared).unwrap(), registrations);
    assert_eq!(fs::read(peer).unwrap(), peer_bytes);
    assert_eq!(fs::read(project_path).unwrap(), project_bytes);
    assert_eq!(
        run(root.path(), "target", false).1.unwrap()["status"],
        "already_absent"
    );
}

#[test]
fn receipt_dependency_blocks_without_mutation() {
    let root = TemporaryDirectory::new("delete-receipt-blocker");
    let project = Project::initialize(root.path()).unwrap();
    session(&project, "target", true);
    let (preview, report) = run(root.path(), "target", true);
    assert!(preview.status.success());
    assert_eq!(report.unwrap()["status"], "eligible");
    research(&project, true);
    let source = root.path().join(".echidna/sessions/target/events.jsonl");
    let before = fs::read(&source).unwrap();
    let (out, report) = run(root.path(), "target", false);
    assert!(!out.status.success());
    let report = report.unwrap();
    assert_eq!(report["status"], "blocked");
    assert_eq!(report["pending"], false);
    assert!(
        report["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["kind"] == "experiment_receipt"
                && entry["reference"] == "target-receipt")
    );
    assert_eq!(fs::read(source).unwrap(), before);
    assert!(!stage(root.path(), "target").exists());
}

#[test]
fn source_and_stage_both_present_are_rejected_without_mutation() {
    let root = TemporaryDirectory::new("delete-source-and-stage");
    let project = Project::initialize(root.path()).unwrap();
    session(&project, "target", false);
    let source = root.path().join(".echidna/sessions/target/events.jsonl");
    let source_before = fs::read(&source).unwrap();
    let staged_session = stage(root.path(), "target").join("session");
    fs::create_dir_all(&staged_session).unwrap();
    let staged_events = staged_session.join("events.jsonl");
    fs::write(&staged_events, &source_before).unwrap();
    let staged_before = fs::read(&staged_events).unwrap();

    let (out, _) = run(root.path(), "target", false);
    assert!(!out.status.success());
    assert_eq!(fs::read(&source).unwrap(), source_before);
    assert_eq!(fs::read(&staged_events).unwrap(), staged_before);
    assert!(stage(root.path(), "target").exists());
}

#[test]
fn unexpected_source_entry_rejects_deletion_without_mutation() {
    let root = TemporaryDirectory::new("delete-source-extra-entry");
    let project = Project::initialize(root.path()).unwrap();
    session(&project, "target", false);
    let session_directory = root.path().join(".echidna/sessions/target");
    let source = session_directory.join("events.jsonl");
    let source_before = fs::read(&source).unwrap();
    let extra = session_directory.join("untracked.data");
    fs::write(&extra, b"preserve this file").unwrap();

    let (out, _) = run(root.path(), "target", false);
    assert!(!out.status.success());
    assert_eq!(fs::read(&source).unwrap(), source_before);
    assert_eq!(fs::read(&extra).unwrap(), b"preserve this file");
    assert!(!stage(root.path(), "target").exists());
}

#[cfg(unix)]
#[test]
fn linked_session_mcp_file_blocks_deletion() {
    let root = TemporaryDirectory::new("delete-linked-mcp");
    let project = Project::initialize(root.path()).unwrap();
    session(&project, "target", false);
    let path = root.path().join(".echidna/sessions/target");
    std::os::unix::fs::symlink("events.jsonl", path.join("mcp.json")).unwrap();
    assert!(!run(root.path(), "target", false).0.status.success());
    assert!(path.join("events.jsonl").exists());
    assert!(path.join("mcp.json").is_symlink());
}

#[test]
fn invalid_session_event_rejects_deletion_without_mutation() {
    let root = TemporaryDirectory::new("delete-invalid-session-event");
    let project = Project::initialize(root.path()).unwrap();
    session(&project, "target", false);
    let source = root.path().join(".echidna/sessions/target/events.jsonl");
    let mut events = fs::read(&source).unwrap();
    let invalid = EventEnvelope::current(
        EventId::new("target-unknown-event"),
        ProjectEventStream::Session(StreamId::new("target")).stream_id(),
        EventSequence::new(2),
        OccurredAt::new("2026-10-26T00:03:00Z"),
        EventType::new("session.unknown"),
        json!({"session_schema_version": 1, "data": {}}),
    );
    events.extend_from_slice(&serde_json::to_vec(&invalid).unwrap());
    events.push(b'\n');
    fs::write(&source, &events).unwrap();
    let before_delete = fs::read(&source).unwrap();

    let (out, _) = run(root.path(), "target", false);
    assert!(!out.status.success());
    assert_eq!(fs::read(&source).unwrap(), before_delete);
    assert!(!stage(root.path(), "target").exists());
}

#[test]
fn deletion_preserves_session_scoped_artifact_records_and_shared_blob() {
    let root = TemporaryDirectory::new("delete-shared-session-artifact");
    let project = Project::initialize(root.path()).unwrap();
    session(&project, "target", false);
    session(&project, "peer", false);
    research(&project, false);
    let (blob, blob_bytes) = shared_session_artifact(&project, "target", "peer");
    let research_path = root.path().join(".echidna/research.jsonl");
    let research_before = fs::read(&research_path).unwrap();
    let peer = root.path().join(".echidna/sessions/peer/events.jsonl");
    let peer_before = fs::read(&peer).unwrap();

    let (out, report) = run(root.path(), "target", false);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(report.unwrap()["status"], "deleted");
    assert!(
        !root
            .path()
            .join(".echidna/sessions/target/events.jsonl")
            .exists()
    );
    assert_eq!(fs::read(&research_path).unwrap(), research_before);
    assert_eq!(fs::read(&peer).unwrap(), peer_before);
    assert_eq!(fs::read(blob).unwrap(), blob_bytes);
}

#[test]
fn interrupted_legacy_stage_is_resumed_and_conflicts_are_visible() {
    let root = TemporaryDirectory::new("delete-staged");
    let project = Project::initialize(root.path()).unwrap();
    session(&project, "target", false);
    let staged = stage(root.path(), "target");
    fs::create_dir(&staged).unwrap();
    fs::rename(
        root.path().join(".echidna/sessions/target"),
        staged.join("session"),
    )
    .unwrap();
    let (out, report) = run(root.path(), "target", true);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(report.unwrap()["pending"], true);
    assert_eq!(
        run(root.path(), "target", false).1.unwrap()["status"],
        "deleted"
    );
    assert!(!staged.exists());
    fs::create_dir(&staged).unwrap();
    fs::create_dir(staged.join("session")).unwrap();
    assert_eq!(
        run(root.path(), "target", false).1.unwrap()["status"],
        "deleted"
    );
    fs::create_dir(&staged).unwrap();
    fs::write(staged.join("unknown"), b"keep").unwrap();
    assert!(!run(root.path(), "target", false).0.status.success());
    assert_eq!(fs::read(staged.join("unknown")).unwrap(), b"keep");
}

#[cfg(unix)]
#[test]
fn symlinked_target_or_stage_is_rejected_without_touching_destination() {
    use std::os::unix::fs::symlink;
    let root = TemporaryDirectory::new("delete-symlink");
    Project::initialize(root.path()).unwrap();
    let outside = root.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("events.jsonl"), b"preserve").unwrap();
    symlink(&outside, root.path().join(".echidna/sessions/target")).unwrap();
    assert!(!run(root.path(), "target", false).0.status.success());
    assert_eq!(fs::read(outside.join("events.jsonl")).unwrap(), b"preserve");
    fs::remove_file(root.path().join(".echidna/sessions/target")).unwrap();
    symlink(&outside, stage(root.path(), "target")).unwrap();
    assert!(!run(root.path(), "target", false).0.status.success());
    assert_eq!(fs::read(outside.join("events.jsonl")).unwrap(), b"preserve");
}

#[test]
fn historical_peer_summary_receipt_blocks_even_without_research_evidence_link() {
    let root = TemporaryDirectory::new("delete-peer-summary");
    let project = Project::initialize(root.path()).unwrap();
    session(&project, "target", true);
    session(&project, "peer", false);
    research(&project, false);
    let mut writer = project.open_writer().unwrap();
    let research_store = writer.open_research(None).unwrap();
    let research_events = research_store
        .read_events(&ProjectEventStream::Research.stream_id())
        .unwrap();
    drop(research_store);
    let research_state = echidna::domain::research::ResearchReducer
        .reduce(research_events.clone())
        .unwrap();
    let research_identity =
        ResearchStreamIdentity::from_events(project.project_id().clone(), &research_events)
            .unwrap();
    let ids = BTreeSet::from([ExecutionReceiptId::new("target-receipt")]);
    let context = CompactionValidationContext::new(
        project.project_id(),
        &research_identity,
        &research_state,
        &ids,
    );
    let mut peer_store = writer.open_session(StreamId::new("peer"), None).unwrap();
    let peer_stream = ProjectEventStream::Session(StreamId::new("peer")).stream_id();
    let peer_events = peer_store.read_events(&peer_stream).unwrap();
    let peer_state = SessionReducer.reduce(peer_events).unwrap();
    let summary = SessionSummaryDraft::new(
        EvidenceSpine::new(
            research_identity.clone(),
            vec![TargetSnapshotId::new("snapshot")],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![ExecutionReceiptId::new("target-receipt")],
        )
        .unwrap(),
        NarrativeSummary::new("fixture goal", "fixture progress", vec![], vec![]).unwrap(),
    )
    .unwrap();
    let compaction = peer_state.next_compaction(summary, 0, &context).unwrap();
    let event = SessionEvent::CompactionCreated { compaction }
        .into_envelope(
            EventId::new("peer-summary"),
            peer_stream,
            peer_store.next_sequence().unwrap(),
            OccurredAt::new("2026-10-26T00:01:00Z"),
        )
        .unwrap();
    peer_store.append_event(&event).unwrap();
    drop(peer_store);
    drop(writer);
    let (out, value) = run(root.path(), "target", false);
    assert!(!out.status.success());
    let value = value.unwrap();
    assert!(
        value["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["kind"] == "summary_receipt"
                && b["source"] == "session:peer:peer-summary"
                && b["reference"] == "target-receipt")
    );
}

#[test]
fn deletion_excludes_writers_and_the_target_driver_but_allows_a_peer_chat() {
    let root = TemporaryDirectory::new("delete-leases");
    let project = Project::initialize(root.path()).unwrap();
    session(&project, "target", false);
    let source = root.path().join(".echidna/sessions/target/events.jsonl");
    let original = fs::read(&source).unwrap();
    let writer = project.open_writer().unwrap();
    for check in [true, false] {
        let (out, report) = run(root.path(), "target", check);
        assert!(!out.status.success());
        assert_eq!(report.unwrap()["blockers"][0]["kind"], "project_busy");
        assert_eq!(fs::read(&source).unwrap(), original);
    }
    drop(writer);

    let runtime = fs::File::create(root.path().join(".echidna/chat.runtime.lock")).unwrap();
    runtime.try_lock().unwrap();
    let (out, report) = run(root.path(), "target", false);
    assert!(!out.status.success());
    assert_eq!(report.unwrap()["blockers"][0]["kind"], "project_busy");
    assert_eq!(fs::read(&source).unwrap(), original);
    drop(runtime);

    let config = root.path().join("provider.toml");
    fs::write(&config, provider_config::fixture()).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_echidna"))
        .current_dir(root.path())
        .args([
            "chat",
            "--config",
            config.to_str().unwrap(),
            "--output-format",
            "jsonl",
        ])
        .env("CYBER_AGENT_PRIMARY_API_KEY", "fixture")
        .env("CYBER_AGENT_VISION_API_KEY", "fixture")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut active = String::new();
    loop {
        let mut line = String::new();
        assert_ne!(
            stdout.read_line(&mut line).unwrap(),
            0,
            "Chat exited before ready"
        );
        let value: Value = serde_json::from_str(&line).unwrap();
        if value["type"] == "session" {
            active = value["session_id"].as_str().unwrap().to_owned();
        }
        if value["type"] == "input" && value["mode"] == "task" {
            break;
        }
    }
    let live = root
        .path()
        .join(".echidna/sessions")
        .join(&active)
        .join("events.jsonl");
    let before = fs::read(&live).unwrap();
    for check in [true, false] {
        let (out, report) = run(root.path(), &active, check);
        assert!(!out.status.success());
        let report = report.unwrap();
        assert_eq!(report["status"], "blocked");
        assert_eq!(report["pending"], false);
        assert_eq!(report["blockers"][0]["kind"], "active_session");
        assert!(!stage(root.path(), &active).exists());
    }
    assert_eq!(
        run(root.path(), "target", true).1.unwrap()["status"],
        "eligible"
    );
    assert_eq!(fs::read(&source).unwrap(), original);
    assert!(run(root.path(), "target", false).0.status.success());
    assert!(!source.exists());
    assert_eq!(fs::read(&live).unwrap(), before);
    child.stdin.as_mut().unwrap().write_all(b"/exit\n").unwrap();
    assert!(child.wait().unwrap().success());
    assert!(run(root.path(), &active, false).0.status.success());
}

#[test]
fn project_reset_requires_the_exact_project_and_exclusive_access_and_keeps_settings() {
    let root = TemporaryDirectory::new("project-reset");
    let project = Project::initialize(root.path()).unwrap();
    let control = root.path().join(".echidna");
    let run_reset = |confirm: &std::path::Path| {
        Command::new(env!("CARGO_BIN_EXE_echidna"))
            .current_dir(root.path())
            .args(["session", "reset", "--confirm-project"])
            .arg(confirm)
            .output()
            .unwrap()
    };
    session(&project, "target", true);
    session(&project, "peer", false);
    research(&project, true);
    let history = control.join("sessions/target/events.jsonl");
    let data = fs::read(&history).unwrap();
    for directory in [
        "memory/agents/one",
        "cache",
        "artifacts/blobs",
        "evolution/one",
    ] {
        fs::create_dir_all(control.join(directory)).unwrap();
        fs::write(control.join(directory).join("private"), "old").unwrap();
    }
    let pending = stage(root.path(), "interrupted");
    fs::create_dir_all(pending.join("session")).unwrap();
    fs::write(control.join("mcp.json"), "shared").unwrap();
    fs::write(control.join("other"), "unrelated").unwrap();
    fs::write(root.path().join("notes"), "keep").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.path(), control.join("memory/external")).unwrap();

    assert!(!run_reset(&control).status.success());
    let lease = fs::File::create(control.join("chat.runtime.lock")).unwrap();
    lease.try_lock_shared().unwrap();
    assert!(!run_reset(project.root()).status.success());
    drop(lease);
    let writer = project.open_writer().unwrap();
    assert!(!run_reset(project.root()).status.success());
    drop(writer);
    let linked = root.path().join("shared-record");
    fs::hard_link(control.join("research.jsonl"), &linked).unwrap();
    let original = fs::read(&linked).unwrap();
    assert!(!run_reset(project.root()).status.success());
    assert_eq!(fs::read(&linked).unwrap(), original);
    fs::remove_file(linked).unwrap();
    assert_eq!(fs::read(&history).unwrap(), data);
    let result = run_reset(project.root());
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let receipt: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(receipt["status"], "reset");
    assert_eq!(receipt["project_root"], project.root().to_str().unwrap());
    assert_eq!(fs::read_dir(control.join("sessions")).unwrap().count(), 0);
    assert!(fs::read(control.join("research.jsonl")).unwrap().is_empty());
    assert!(control.join("artifacts/recovery").is_dir());
    for name in [
        "memory/agents",
        "artifacts/blobs",
        "evolution/one",
        "cache/private",
    ] {
        assert!(!control.join(name).exists());
    }
    assert!(!pending.exists());
    assert_eq!(fs::read(control.join("mcp.json")).unwrap(), b"shared");
    assert_eq!(fs::read(control.join("other")).unwrap(), b"unrelated");
    assert_eq!(fs::read(root.path().join("notes")).unwrap(), b"keep");
    let reopened = Project::discover(root.path()).unwrap();
    session(&reopened, "new", false);
    assert!(run(root.path(), "new", true).0.status.success());
}

#[test]
fn deletion_uses_legacy_control_directory_in_place() {
    let root = TemporaryDirectory::new("delete-legacy-layout");
    let project = Project::initialize(root.path()).unwrap();
    session(&project, "target", false);
    fs::rename(
        root.path().join(".echidna"),
        root.path().join(".cyber-agent"),
    )
    .unwrap();
    let (out, report) = run(root.path(), "target", false);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(report.unwrap()["status"], "deleted");
    assert!(root.path().join(".cyber-agent/research.jsonl").exists());
    assert!(!root.path().join(".echidna").exists());
}
