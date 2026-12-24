//! Typed RSI provenance in actual Session deletion CLI fixtures.
use std::fs;
use std::process::Command;

use crate::adapters::project_event_store::{Project, ProjectEventStream};
use crate::domain::agent_definition::AgentDefinitionBinding;
use crate::domain::agent_evolution::{
    EvolutionExperience, EvolutionState, PublishedScript, ScriptFile,
};
use crate::domain::context::{ProviderSessionId, ProviderSessionRef, ProviderSessionRole};
use crate::domain::events::{EventId, OccurredAt, StreamId};
use crate::domain::session::SessionEvent;
use crate::domain::tools::ToolCallId;
use crate::ports::EventSink;
use crate::support::TemporaryDirectory;
use serde_json::Value;
use sha2::{Digest, Sha256};

fn start(project: &Project, id: &str, binding: Option<AgentDefinitionBinding>) {
    let stream = StreamId::new(id);
    let provider = ProviderSessionRef {
        id: ProviderSessionId::new(format!("provider-{id}")),
        role: ProviderSessionRole::Primary,
        generation: 1,
    };
    let event = match binding {
        Some(binding) => SessionEvent::StartedWithAgent {
            primary_provider_session: provider,
            binding,
        },
        None => SessionEvent::Started {
            primary_provider_session: provider,
        },
    };
    let mut writer = project.open_writer().unwrap();
    let mut store = writer.open_session(stream.clone(), None).unwrap();
    let event = event
        .into_envelope(
            EventId::new(format!("{id}-start")),
            ProjectEventStream::Session(stream).stream_id(),
            store.next_sequence().unwrap(),
            OccurredAt::new("2026-10-26T00:00:00Z"),
        )
        .unwrap();
    store.append_event(&event).unwrap();
}

fn evolved(reference: &str, script_session: &str) -> AgentDefinitionBinding {
    let binding = crate::improvement_policy::binding(Some(true));
    let digest = binding.definition().digest().as_str().to_owned();
    binding
        .definition()
        .with_evolution(
            None,
            None,
            EvolutionState {
                base_source_digest: digest.clone(),
                parent_digest: digest,
                reason: "fixture reason".into(),
                basis: vec!["fixture basis".into()],
                rollback_to: None,
                tools: vec![PublishedScript {
                    name: "fixture".into(),
                    description: "fixture script".into(),
                    argv: vec!["fixture.sh".into()],
                    dependencies: vec![],
                    files: vec![ScriptFile {
                        path: "fixture.sh".into(),
                        blake3: "a".repeat(64),
                    }],
                    test_session_id: StreamId::new(script_session),
                    test_call_id: ToolCallId::new("call"),
                    test_receipt_event_id: EventId::new("test-receipt"),
                }],
                experiences: vec![EvolutionExperience {
                    cue: "fixture".into(),
                    change: "fixture change".into(),
                    attempt_id: "fixture-attempt".into(),
                    references: vec![EventId::new(reference)],
                }],
            },
        )
        .unwrap()
        .bind(None, None)
        .unwrap()
}

fn delete(root: &std::path::Path) -> (std::process::Output, Value) {
    let output = Command::new(env!("CARGO_BIN_EXE_echidna"))
        .current_dir(root)
        .args(["session", "delete", "target"])
        .output()
        .unwrap();
    let value = serde_json::from_slice(&output.stdout).unwrap();
    (output, value)
}

#[test]
fn historical_rsi_revision_blocks_only_exact_typed_source() {
    let root = TemporaryDirectory::new("delete-rsi-revision");
    let project = Project::initialize(root.path()).unwrap();
    start(&project, "target", None);
    let binding = evolved("target-start", "target");
    let revisions = root
        .path()
        .join(".echidna/evolution/improvement-policy/revisions");
    fs::create_dir_all(&revisions).unwrap();
    let file = revisions.join(format!("{}.json", binding.definition().digest().as_str()));
    fs::write(&file, serde_json::to_vec(binding.definition()).unwrap()).unwrap();
    let (output, report) = delete(root.path());
    assert!(!output.status.success(), "{report}");
    assert_eq!(report["status"], "blocked");
    let blockers = report["blockers"].as_array().unwrap();
    assert!(
        blockers
            .iter()
            .any(|item| item["kind"] == "rsi_script" && item["reference"] == "test-receipt")
    );
    assert!(
        blockers
            .iter()
            .any(|item| item["kind"] == "rsi_experience" && item["reference"] == "target-start")
    );
    assert!(
        root.path()
            .join(".echidna/sessions/target/events.jsonl")
            .exists()
    );
    fs::remove_file(file).unwrap();
    let unrelated = evolved("other-event", "other-session");
    fs::write(
        revisions.join(format!("{}.json", unrelated.definition().digest().as_str())),
        serde_json::to_vec(unrelated.definition()).unwrap(),
    )
    .unwrap();
    let (output, report) = delete(root.path());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(report["status"], "deleted");
}

#[test]
fn peer_already_in_legacy_stage_still_blocks_its_rsi_source() {
    let root = TemporaryDirectory::new("delete-staged-peer-reference");
    let project = Project::initialize(root.path()).unwrap();
    start(&project, "target", None);
    start(
        &project,
        "peer",
        Some(evolved("target-start", "other-session")),
    );
    let staged = root
        .path()
        .join(".echidna")
        .join(format!(".web-session-delete-{:x}", Sha256::digest(b"peer")));
    fs::create_dir(&staged).unwrap();
    fs::rename(
        root.path().join(".echidna/sessions/peer"),
        staged.join("session"),
    )
    .unwrap();
    let (output, report) = delete(root.path());
    assert!(!output.status.success(), "{report}");
    assert!(
        report["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["kind"] == "rsi_experience"
                && item["source"].as_str().unwrap().contains("session:peer:"))
    );
    assert!(staged.join("session/events.jsonl").exists());
    assert!(
        root.path()
            .join(".echidna/sessions/target/events.jsonl")
            .exists()
    );
}

#[cfg(unix)]
#[test]
fn pinned_project_rejects_replaced_root_and_keeps_lease_on_original_control() {
    use std::os::unix::fs::symlink;
    let root = TemporaryDirectory::new("delete-pinned-project");
    let project = Project::initialize(root.path()).unwrap();
    let (original_root, original_control) = project.pin_deletion_control().unwrap();
    let moved = root.path().with_extension("moved");
    fs::rename(root.path(), &moved).unwrap();
    fs::create_dir(root.path()).unwrap();
    fs::create_dir(root.path().join(".echidna")).unwrap();
    fs::write(root.path().join(".echidna/foreign"), b"preserve").unwrap();
    assert!(project.pin_deletion_control().is_err());
    project
        .verify_pinned_directories(&original_root, &original_control)
        .unwrap();
    let runtime = project
        .acquire_chat_runtime_lease_in(&original_control, true)
        .unwrap();
    let writer = project.open_writer_in(&original_control).unwrap();
    assert!(!root.path().join(".echidna/chat.runtime.lock").exists());
    assert!(!root.path().join(".echidna/writer.lock").exists());
    assert_eq!(
        fs::read(root.path().join(".echidna/foreign")).unwrap(),
        b"preserve"
    );
    drop((runtime, writer));
    fs::remove_file(root.path().join(".echidna/foreign")).unwrap();
    fs::remove_dir(root.path().join(".echidna")).unwrap();
    fs::remove_dir(root.path()).unwrap();
    symlink(&moved, root.path()).unwrap();
    assert!(project.pin_deletion_control().is_err());
    fs::remove_file(root.path()).unwrap();
    fs::rename(moved, root.path()).unwrap();
}

#[cfg(unix)]
#[test]
fn pinned_dependency_scan_keeps_original_receipt_after_root_replacement() {
    use crate::domain::events::{EventEnvelope, EventType};
    use crate::domain::research::{
        CapsuleId, ExecutionReceiptId, ExperimentCapsuleDraft, ExperimentDraft, ExperimentId,
        ExperimentRecord, ExperimentResult, HypothesisDraft, HypothesisId, HypothesisRecord,
        HypothesisStatus, ResearchEvent, TargetKind, TargetSnapshotDraft, TargetSnapshotId,
        TargetSnapshotRecord,
    };
    use crate::domain::tools::{ExecutionId, ExecutionReceipt, ToolResultStatus};
    use serde_json::json;

    let root = TemporaryDirectory::new("delete-pinned-dependencies");
    let project = Project::initialize(root.path()).unwrap();
    start(&project, "target", None);
    let mut writer = project.open_writer().unwrap();
    let mut session = writer.open_session(StreamId::new("target"), None).unwrap();
    let receipt = SessionEvent::ExecutionReceiptRecorded {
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
    }
    .into_envelope(
        EventId::new("target-receipt"),
        ProjectEventStream::Session(StreamId::new("target")).stream_id(),
        session.next_sequence().unwrap(),
        OccurredAt::new("2026-10-26T00:00:00Z"),
    )
    .unwrap();
    session.append_event(&receipt).unwrap();
    drop(session);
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
    let mut store = writer.open_research(None).unwrap();
    for (index, event) in [
        ResearchEvent::TargetSnapshotRecorded(snapshot),
        ResearchEvent::HypothesisRecorded {
            record: hypothesis,
            keep_independent: false,
        },
        ResearchEvent::ExperimentRecorded {
            experiment,
            capsule: Box::new(capsule),
            rerun_reason: None,
        },
    ]
    .into_iter()
    .enumerate()
    {
        let envelope = EventEnvelope::current(
            EventId::new(format!("research-{index}")),
            ProjectEventStream::Research.stream_id(),
            store.next_sequence().unwrap(),
            OccurredAt::new("2026-10-26T00:00:00Z"),
            EventType::new(event.event_type().as_str()),
            event.encode_payload().unwrap(),
        );
        store.append_event(&envelope).unwrap();
    }
    drop(store);
    drop(writer);
    let (_root_fd, control) = project.pin_deletion_control().unwrap();
    let _runtime = project
        .acquire_chat_runtime_lease_in(&control, true)
        .unwrap();
    let _writer = project.open_writer_in(&control).unwrap();
    let sessions = project.open_sessions_in(&control).unwrap();
    let moved = root.path().with_extension("moved");
    fs::rename(root.path(), &moved).unwrap();
    fs::create_dir(root.path()).unwrap();
    let replacement = Project::initialize(root.path()).unwrap();
    let (_replacement_root, replacement_control) = replacement.pin_deletion_control().unwrap();
    assert!(
        replacement
            .read_research_in(&replacement_control)
            .unwrap()
            .is_empty()
    );
    let events = project.read_research_in(&control).unwrap();
    let last = events.last().unwrap();
    let event = ResearchEvent::decode(last.event_type.as_str(), last.payload.clone()).unwrap();
    assert_eq!(
        event
            .execution_receipt_references()
            .map(|id| id.as_str())
            .collect::<Vec<_>>(),
        ["target-receipt"]
    );
    let target = project
        .read_session_in(&sessions, &StreamId::new("target"))
        .unwrap();
    assert!(
        target
            .iter()
            .any(|event| event.event_id.as_str() == "target-receipt")
    );
    let state = crate::domain::session::SessionReducer
        .reduce(target)
        .unwrap();
    let mut catalog = crate::domain::research::ResearchReferenceCatalog::default();
    for record in state.execution_receipts() {
        catalog
            .insert_execution_receipt(
                ExecutionReceiptId::new(record.event_id.as_str()),
                record.receipt.clone(),
            )
            .unwrap();
    }
    crate::domain::project_stream::ProjectStreamReducer
        .reduce(events, &catalog)
        .unwrap();
    fs::remove_dir_all(root.path()).unwrap();
    fs::rename(moved, root.path()).unwrap();
}
