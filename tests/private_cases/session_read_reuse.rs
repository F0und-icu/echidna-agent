//! Reused Session reads retain exact bytes, strict replay and Summary sources.

use std::fs;

use serde_json::{Value, json};

use crate::adapters::agent_definition::{bind_definition, builtin_definition};
use crate::adapters::project_event_store::{Project, ProjectEventStream};
use crate::adapters::research_projection::{
    ProjectReadContext, SessionReceiptCatalogCache, load_reference_catalog,
};
use crate::adapters::session_compaction::{
    load_historical_session_compaction_facts, load_resume_compaction_facts,
    load_session_compaction_facts, load_session_compaction_facts_from_read,
};
use crate::adapters::tools::ToolRegistry;
use crate::app::session::SessionProjection;
use crate::domain::agent_definition::BuiltinAgentTemplate;
use crate::domain::context::{
    ContextWindowPolicy, ProviderSessionId, ProviderSessionRef, ProviderSessionRole,
};
use crate::domain::events::{EventEnvelope, EventId, EventSequence, OccurredAt, StreamId};
use crate::domain::model::{CapabilityMappingVersion, ContentItem, ModelCapabilities};
use crate::domain::request_audit::{
    RequestAdapterVersion, RequestAuditBinding, RequestAuditRunContext,
};
use crate::domain::session::{SessionEvent, SessionReducer, SessionSourceIdentity, SessionSummary};
use crate::domain::tools::{ExecutionId, ExecutionReceipt, ToolResultStatus};
use crate::ports::EventSink;
use crate::ports::tool::ToolExecutor;
use crate::support::TemporaryDirectory;

fn provider(id: &str) -> ProviderSessionRef {
    ProviderSessionRef {
        id: ProviderSessionId::new(format!("provider-{id}")),
        role: ProviderSessionRole::Primary,
        generation: 1,
    }
}

fn push(events: &mut Vec<EventEnvelope<Value>>, id: &str, event: SessionEvent) {
    let sequence = events.len() as u64 + 1;
    events.push(
        event
            .into_envelope(
                EventId::new(format!("{id}-{sequence}")),
                ProjectEventStream::Session(StreamId::new(id)).stream_id(),
                EventSequence::new(sequence),
                OccurredAt::new("2026-10-26T00:00:00Z"),
            )
            .unwrap(),
    );
}

fn persist(project: &Project, id: &str, events: &[EventEnvelope<Value>]) {
    let mut writer = project.open_writer().unwrap();
    let mut store = writer.open_session(StreamId::new(id), None).unwrap();
    for event in events {
        store.append_event(event).unwrap();
    }
}

fn receipt(id: &str) -> SessionEvent {
    SessionEvent::ExecutionReceiptRecorded {
        receipt: ExecutionReceipt {
            execution_id: ExecutionId::new(format!("execution-{id}")),
            plan_fingerprint: format!("plan-{id}"),
            resolved_tool_plan_fingerprint: None,
            status: ToolResultStatus::Succeeded,
            exit_reason: None,
            output_artifact_ids: Vec::new(),
            output_captures: Vec::new(),
            environment_change: None,
            rerun_reason: None,
            cache_source: None,
            cache_validation: None,
            file_mutations: Vec::new(),
        },
    }
}

#[test]
fn receipt_dependency_detects_every_reference_bearing_research_event() {
    use crate::domain::research::{
        EvidenceLink, EvidenceRef, EvidenceRelation, ExecutionReceiptId, ExperimentCapsuleRecord,
        ExperimentRecord, FindingId, FindingRecord, FindingUpdate, HypothesisId, HypothesisRecord,
        HypothesisUpdate, ResearchEvent,
    };
    let hypothesis: HypothesisRecord = serde_json::from_value(json!({
        "id":"h", "title":"h", "target_id":"t", "attack_surface":"s",
        "vulnerability_class":"v", "entry_point":"e", "sensitive_sink":"s",
        "dedup_key":"d", "rationale":"r", "status":"active", "priority":1
    }))
    .unwrap();
    let finding: FindingRecord = serde_json::from_value(json!({
        "id":"f", "title":"f", "status":"candidate", "target_id":"t",
        "target_version":"1", "vulnerability_class":"v", "entry_point":"e",
        "sensitive_sink":"s", "dedup_key":"d", "impact":"i"
    }))
    .unwrap();
    let experiment: ExperimentRecord = serde_json::from_value(json!({
        "id":"e", "hypothesis_id":"h", "target_snapshot_id":"s", "capsule_id":"c",
        "goal":"g", "action_fingerprint":"a", "result":"pending"
    }))
    .unwrap();
    let capsule: ExperimentCapsuleRecord = serde_json::from_value(json!({
        "id":"c", "experiment_id":"e", "target_snapshot_id":"s", "normalized_action":"a",
        "tool_version":"v", "toolchain_fingerprint":"t"
    }))
    .unwrap();
    let receipt = EvidenceLink {
        relation: EvidenceRelation::Supports,
        evidence: EvidenceRef::ExecutionReceipt(ExecutionReceiptId::new("receipt")),
    };
    for (links, expected) in [
        (Vec::new(), false),
        (
            vec![EvidenceLink {
                relation: EvidenceRelation::Supports,
                evidence: EvidenceRef::Artifact(crate::domain::artifacts::ArtifactId::new(
                    "artifact",
                )),
            }],
            false,
        ),
        (vec![receipt], true),
    ] {
        let mut hypothesis = hypothesis.clone();
        hypothesis.evidence_links = links.clone();
        let mut finding = finding.clone();
        finding.evidence_links = links.clone();
        let events = [
            ResearchEvent::HypothesisRecorded {
                record: hypothesis,
                keep_independent: false,
            },
            ResearchEvent::HypothesisUpdated(HypothesisUpdate {
                id: HypothesisId::new("h"),
                status: None,
                evidence_links_add: links.clone(),
                last_action: None,
                next_action: None,
            }),
            ResearchEvent::FindingRecorded {
                record: finding,
                keep_independent: false,
            },
            ResearchEvent::FindingUpdated(FindingUpdate {
                id: FindingId::new("f"),
                status: None,
                target_snapshot_ids_add: vec![],
                prerequisites_add: vec![],
                evidence_links_add: links,
                impact: None,
            }),
        ];
        for event in events {
            assert_eq!(event.requires_execution_receipts(), expected);
        }
        let mut capsule = capsule.clone();
        if expected {
            capsule
                .execution_receipt_ids
                .push(ExecutionReceiptId::new("receipt"));
        }
        assert_eq!(
            ResearchEvent::ExperimentRecorded {
                experiment: experiment.clone(),
                capsule: Box::new(capsule),
                rerun_reason: None
            }
            .requires_execution_receipts(),
            expected
        );
    }
}

#[test]
fn new_generic_read_defers_peer_validation_until_receipts_are_referenced() {
    use crate::domain::events::EventType;
    use crate::domain::research::{
        CapsuleId, EvidenceLink, EvidenceRef, EvidenceRelation, ExecutionReceiptId,
        ExperimentCapsuleDraft, ExperimentDraft, ExperimentId, ExperimentRecord, ExperimentResult,
        HypothesisDraft, HypothesisId, HypothesisRecord, HypothesisStatus, HypothesisUpdate,
        ResearchEvent, TargetKind, TargetSnapshotDraft, TargetSnapshotId, TargetSnapshotRecord,
    };

    let root = TemporaryDirectory::new("new-generic-receipt-dependency");
    let project = Project::initialize(root.path()).unwrap();
    let mut peer = Vec::new();
    push(
        &mut peer,
        "peer",
        SessionEvent::Started {
            primary_provider_session: provider("peer"),
        },
    );
    push(&mut peer, "peer", receipt("peer"));
    persist(&project, "peer", &peer);
    let peer_path = project
        .session_stream_path_existing(&StreamId::new("peer"))
        .unwrap();
    let valid_peer = fs::read(&peer_path).unwrap();
    let mut cache = SessionReceiptCatalogCache::default();
    ProjectReadContext::load(&project, &mut cache, None).unwrap();

    let hypothesis = HypothesisRecord::from_draft(HypothesisDraft {
        id: HypothesisId::new("hypothesis"),
        title: "Fixture hypothesis".into(),
        target_id: "fixture.target".into(),
        attack_surface: "surface".into(),
        vulnerability_class: "class".into(),
        entry_point: "entry".into(),
        sensitive_sink: "sink".into(),
        rationale: "fixture".into(),
        status: HypothesisStatus::Active,
        priority: 1,
        evidence_links: Vec::new(),
        last_action: None,
        next_action: None,
    })
    .unwrap();
    let append = |event: ResearchEvent, id: &str| {
        let mut writer = project.open_writer().unwrap();
        let mut store = writer.open_research(None).unwrap();
        let envelope = EventEnvelope::current(
            EventId::new(id),
            ProjectEventStream::Research.stream_id(),
            store.next_sequence().unwrap(),
            OccurredAt::new("2026-10-26T00:00:00Z"),
            EventType::new(event.event_type().as_str()),
            event.encode_payload().unwrap(),
        );
        store.append_event(&envelope).unwrap();
    };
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
    append(
        ResearchEvent::TargetSnapshotRecorded(snapshot),
        "snapshot-event",
    );
    append(
        ResearchEvent::HypothesisRecorded {
            record: hypothesis,
            keep_independent: false,
        },
        "hypothesis-event",
    );
    fs::write(&peer_path, b"invalid peer JSON\n").unwrap();
    let generic = ProjectReadContext::load_for_new_generic(&project, &mut cache, None).unwrap();
    assert_eq!(generic.research_state().applied_event_count(), 2);
    assert!(ProjectReadContext::load(&project, &mut cache, None).is_err());
    fs::write(&peer_path, &valid_peer).unwrap();
    let full = ProjectReadContext::load(&project, &mut cache, None).unwrap();
    assert_eq!(full.references().execution_receipts().count(), 1);
    fs::write(&peer_path, b"invalid peer JSON\n").unwrap();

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
            execution_ids: vec![ExecutionId::new("execution-peer")],
            input_artifact_ids: vec![],
            environment_delta: String::new(),
            account_prerequisites: vec![],
            toolchain_fingerprint: "toolchain".into(),
            execution_receipt_ids: vec![ExecutionReceiptId::new("peer-2")],
            output_artifact_ids: vec![],
        },
    )
    .unwrap();
    append(
        ResearchEvent::ExperimentRecorded {
            experiment,
            capsule: Box::new(capsule),
            rerun_reason: None,
        },
        "experiment-event",
    );
    append(
        ResearchEvent::HypothesisUpdated(HypothesisUpdate {
            id: HypothesisId::new("hypothesis"),
            status: None,
            evidence_links_add: vec![EvidenceLink {
                relation: EvidenceRelation::Supports,
                evidence: EvidenceRef::ExecutionReceipt(ExecutionReceiptId::new("peer-2")),
            }],
            last_action: None,
            next_action: None,
        }),
        "hypothesis-receipt-event",
    );
    assert!(ProjectReadContext::load_for_new_generic(&project, &mut cache, None).is_err());
    fs::write(&peer_path, &valid_peer).unwrap();
    let generic = ProjectReadContext::load_for_new_generic(&project, &mut cache, None).unwrap();
    let strict = ProjectReadContext::load(&project, &mut cache, None).unwrap();
    assert_eq!(generic.references().execution_receipts().count(), 1);
    assert_eq!(generic.research_state().applied_event_count(), 4);
    assert_eq!(
        serde_json::to_value(generic.research_state()).unwrap(),
        serde_json::to_value(strict.research_state()).unwrap()
    );

    let path = project.research_stream_path_existing().unwrap();
    let original = fs::read(&path).unwrap();
    fs::write(&path, b"invalid project JSON\n").unwrap();
    assert!(ProjectReadContext::load_for_new_generic(&project, &mut cache, None).is_err());
    fs::write(path, original).unwrap();
}

#[test]
fn project_research_cache_reuses_exact_prefix_and_rejects_rewritten_history() {
    use crate::domain::artifacts::BlobId;
    use crate::domain::events::EventType;
    use crate::domain::memory::{MemoryEvent, MemoryPath, MemoryRevision, MemoryScope};
    use crate::domain::research::ResearchEvent;
    let root = TemporaryDirectory::new("research-projection-frontier");
    let project = Project::initialize(root.path()).unwrap();
    let mut cache = SessionReceiptCatalogCache::default();
    let empty = ProjectReadContext::load(&project, &mut cache, None).unwrap();
    let warm = ProjectReadContext::load(&project, &mut cache, None).unwrap();
    assert!(std::ptr::eq(empty.research_state(), warm.research_state()));
    assert_eq!(warm.research_state().applied_event_count(), 0);
    drop((empty, warm));
    let memory = ResearchEvent::Memory(MemoryEvent::Changed(MemoryRevision {
        scope: MemoryScope::Project,
        path: MemoryPath::parse("decisions.md").unwrap(),
        old_hash: None,
        new_hash: Some("a".repeat(64)),
        old_blob_id: None,
        new_blob_id: Some(BlobId::new("b".repeat(64)).unwrap()),
        diff_blob_id: Some(BlobId::new("c".repeat(64)).unwrap()),
    }));
    let mut writer = project.open_writer().unwrap();
    let mut store = writer.open_research(None).unwrap();
    let envelope = EventEnvelope::current(
        EventId::new("cache-original"),
        ProjectEventStream::Research.stream_id(),
        store.next_sequence().unwrap(),
        OccurredAt::new("2026-10-26T00:00:00Z"),
        EventType::new(memory.event_type().as_str()),
        memory.encode_payload().unwrap(),
    );
    store.append_event(&envelope).unwrap();
    drop(store);
    drop(writer);
    let appended = ProjectReadContext::load(&project, &mut cache, None).unwrap();
    assert_eq!(appended.research_state().applied_event_count(), 1);
    assert_eq!(
        appended.project_hash,
        crate::domain::session::SessionSourceIdentity::project_hash_for_events(&appended.events)
            .unwrap()
    );
    assert!(
        appended
            .memory_state()
            .unwrap()
            .latest(
                &MemoryScope::Project,
                &MemoryPath::parse("decisions.md").unwrap()
            )
            .is_some()
    );
    let unchanged = ProjectReadContext::load(&project, &mut cache, None).unwrap();
    assert!(std::ptr::eq(
        appended.research_state(),
        unchanged.research_state()
    ));
    let path = project.research_stream_path_existing().unwrap();
    let original = fs::read_to_string(&path).unwrap();
    let tampered = original.replace("cache-original", "cache-modified");
    assert_ne!(tampered, original);
    fs::write(&path, &tampered).unwrap();
    for _ in 0..2 {
        assert!(ProjectReadContext::load(&project, &mut cache, None).is_err());
    }
    fs::write(&path, &original).unwrap();
    ProjectReadContext::load(&project, &mut cache, None).unwrap();
    // A valid JSON suffix can fail semantic reduction after scanning succeeds.
    // That failure must not discard the previously validated prefix either.
    let mut conflicting = envelope.clone();
    conflicting.sequence = EventSequence::new(2);
    conflicting.payload["data"]["data"]["revision"]["path"] = json!("core.md");
    fs::write(
        &path,
        format!(
            "{original}{}\n",
            serde_json::to_string(&conflicting).unwrap()
        ),
    )
    .unwrap();
    assert!(ProjectReadContext::load(&project, &mut cache, None).is_err());
    fs::write(&path, &tampered).unwrap();
    assert!(ProjectReadContext::load(&project, &mut cache, None).is_err());
    fs::write(&path, &original).unwrap();
    let restored = ProjectReadContext::load(&project, &mut cache, None).unwrap();
    assert_eq!(restored.project_hash, appended.project_hash);
    let reformatted = original.replacen("\":", "\": ", 1);
    assert_ne!(reformatted, original);
    assert_eq!(
        serde_json::from_str::<Value>(&original).unwrap(),
        serde_json::from_str::<Value>(&reformatted).unwrap()
    );
    fs::write(&path, reformatted).unwrap();
    let _error = ProjectReadContext::load(&project, &mut cache, None)
        .err()
        .expect("reformatted prefix bytes must be rejected");
}

#[test]
fn committed_session_receipts_are_reused_by_memory_without_losing_new_receipts() {
    let root = TemporaryDirectory::new("committed-receipt-memory-cache");
    let project = Project::initialize(root.path()).unwrap();
    let id = StreamId::new("current");
    let mut events = Vec::new();
    push(
        &mut events,
        "current",
        SessionEvent::Started {
            primary_provider_session: provider("current"),
        },
    );
    persist(&project, "current", &events);
    let mut state = SessionReducer.reduce(events.clone()).unwrap();
    let mut cache = SessionReceiptCatalogCache::default();
    let mut writer = project.open_writer().unwrap();
    let project_before = ProjectReadContext::load(&project, &mut cache, None).unwrap();
    let (mut store, _) = writer.open_session_projection(id.clone(), None).unwrap();
    for next in [
        receipt("first"),
        SessionEvent::HistoryItemRecorded {
            item: ContentItem::user_text("Continue"),
        },
        receipt("second"),
    ] {
        push(&mut events, "current", next);
        let event = events.last().unwrap();
        store.append_event(event).unwrap();
        SessionReducer.apply(&mut state, event.clone()).unwrap();
        cache.remember_validated_session(
            &id,
            &state,
            store.projection_cursor().file_revision().clone(),
        );
        let (reused, digest) = cache.refresh_with_session(&project, None).unwrap();
        let project_after = ProjectReadContext::load(&project, &mut cache, None).unwrap();
        assert!(
            std::ptr::eq(
                project_before.research_state(),
                project_after.research_state()
            ),
            "new receipts must not replay an unchanged Project stream"
        );
        let strict = load_reference_catalog(&project).unwrap();
        assert_eq!(
            reused.execution_receipts().collect::<Vec<_>>(),
            strict.execution_receipts().collect::<Vec<_>>()
        );
        assert_eq!(
            reused.execution_receipts().count(),
            state.execution_receipt_count() as usize
        );
        cache.remember_validated_session(
            &id,
            &state,
            store.projection_cursor().file_revision().clone(),
        );
        let (again, unchanged) = cache.refresh_with_session(&project, None).unwrap();
        assert_eq!(digest, unchanged);
        assert_eq!(
            again.execution_receipts().collect::<Vec<_>>(),
            reused.execution_receipts().collect::<Vec<_>>()
        );
    }
}

#[test]
fn memory_content_cache_observes_external_edits_deletion_and_scope_changes() {
    use crate::adapters::project_memory::{LocalProjectMemory, MemoryReadCache};
    use crate::domain::memory::{MemoryPath, MemoryScope};
    let root = TemporaryDirectory::new("memory-content-reuse");
    let project = Project::initialize(root.path()).unwrap();
    let memory = LocalProjectMemory::with_scope(&project, MemoryScope::Project);
    let path = MemoryPath::parse("core.md").unwrap();
    let mut cache = MemoryReadCache::default();
    for content in ["first", "second", "second"] {
        memory.replace(&path, content).unwrap();
        assert_eq!(
            memory.read_cached(&path, &mut cache).unwrap(),
            memory.read(&path).unwrap()
        );
    }
    fs::remove_file(project.control_directory().join("memory/core.md")).unwrap();
    assert_eq!(memory.read_cached(&path, &mut cache).unwrap().content, None);
    memory.replace(&path, "recreated").unwrap();
    assert_eq!(
        memory
            .read_cached(&path, &mut cache)
            .unwrap()
            .content
            .as_deref(),
        Some("recreated")
    );
    let other_root = TemporaryDirectory::new("memory-content-other");
    let other = Project::initialize(other_root.path()).unwrap();
    let other_memory = LocalProjectMemory::with_scope(&other, MemoryScope::Project);
    assert_eq!(
        other_memory.read_cached(&path, &mut cache).unwrap().content,
        None
    );
}

#[test]
fn locked_current_reuse_and_warm_peer_cache_preserve_strict_byte_validation() {
    for change in [
        "receipt_rewrite",
        "invalid_transition",
        "corrupt_json",
        "append",
        "invalid_append",
    ] {
        let root = TemporaryDirectory::new("session-read-peer");
        let project = Project::initialize(root.path()).unwrap();
        let mut current_events = Vec::new();
        let mut peer_events = Vec::new();
        for (id, events) in [("current", &mut current_events), ("peer", &mut peer_events)] {
            push(
                events,
                id,
                SessionEvent::Started {
                    primary_provider_session: provider(id),
                },
            );
            push(events, id, receipt(id));
            persist(&project, id, events);
        }
        let current_id = StreamId::new("current");
        let current = SessionReducer.reduce(current_events).unwrap();
        let peer_path = project
            .session_stream_path_existing(&StreamId::new("peer"))
            .unwrap();
        let original = fs::read(&peer_path).unwrap();
        let metadata = fs::metadata(&peer_path).unwrap();
        let mut cache = SessionReceiptCatalogCache::default();
        cache.prepare_resume_peers(&project, &current_id).unwrap();
        let mut writer = project.open_writer().unwrap();
        let expected = load_reference_catalog(&project).unwrap();
        let (cold, original_digest) = cache.refresh_with_session(&project, None).unwrap();
        assert_eq!(
            cold.execution_receipts().collect::<Vec<_>>(),
            expected.execution_receipts().collect::<Vec<_>>()
        );
        let warm =
            ProjectReadContext::load(&project, &mut cache, Some((&current_id, &current))).unwrap();
        assert_eq!(warm.receipt_digest(), original_digest);
        assert_eq!(warm.references().execution_receipts().count(), 2);

        if change.ends_with("append") {
            push(
                &mut peer_events,
                "peer",
                if change == "append" {
                    receipt("peer-extra")
                } else {
                    SessionEvent::Started {
                        primary_provider_session: provider("invalid-peer"),
                    }
                },
            );
            let mut store = writer.open_session(StreamId::new("peer"), None).unwrap();
            store.append_event(peer_events.last().unwrap()).unwrap();
        } else {
            let text = String::from_utf8(original.clone()).unwrap();
            let rewritten = match change {
                "receipt_rewrite" => text.replace("plan-peer", "plan-PEER"),
                "invalid_transition" => text.replace("session.started", "session.resumed"),
                "corrupt_json" => format!("!{}", &text[1..]),
                _ => unreachable!(),
            };
            assert_ne!(rewritten.as_bytes(), original);
            fs::write(&peer_path, rewritten).unwrap();
            fs::OpenOptions::new()
                .write(true)
                .open(&peer_path)
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(metadata.modified().unwrap()))
                .unwrap();
            let changed = fs::metadata(&peer_path).unwrap();
            assert_eq!(changed.len(), metadata.len());
            assert_eq!(changed.modified().unwrap(), metadata.modified().unwrap());
        }
        let changed_bytes = fs::read(&peer_path).unwrap();
        let strict = load_reference_catalog(&project);
        let reused = ProjectReadContext::load(&project, &mut cache, Some((&current_id, &current)));
        match change {
            "receipt_rewrite" | "append" => {
                let strict = strict.unwrap();
                let reused = reused.unwrap();
                assert_ne!(reused.receipt_digest(), original_digest, "{change}");
                assert_eq!(
                    reused.references().execution_receipts().collect::<Vec<_>>(),
                    strict.execution_receipts().collect::<Vec<_>>()
                );
                assert_eq!(
                    reused.references().execution_receipts().count(),
                    if change == "append" { 3 } else { 2 }
                );
            }
            _ => {
                let strict_error = strict.err().unwrap();
                let reused_error = reused.err().unwrap();
                assert!(strict_error.contains("Session `peer`"), "{strict_error}");
                assert!(reused_error.contains("Session `peer`"), "{reused_error}");
            }
        }
        assert_eq!(
            fs::read(&peer_path).unwrap(),
            changed_bytes,
            "read changed peer facts"
        );
        fs::write(&peer_path, original).unwrap();
        let (restored, restored_digest) = cache
            .refresh_with_session(&project, Some((&current_id, &current)))
            .unwrap();
        assert_eq!(restored.execution_receipts().count(), 2);
        assert_eq!(restored_digest, original_digest);
    }
}

#[test]
fn resume_receipts_follow_peer_model_changes_and_recheck_rewritten_prefixes() {
    let root = TemporaryDirectory::new("session-read-model-updates");
    let project = Project::initialize(root.path()).unwrap();
    let peer = StreamId::new("peer");
    let mut events = Vec::new();
    push(
        &mut events,
        "peer",
        SessionEvent::Started {
            primary_provider_session: provider("original"),
        },
    );
    push(&mut events, "peer", receipt("source"));
    persist(&project, "peer", &events);
    let path = project.session_stream_path_existing(&peer).unwrap();
    let mut cache = SessionReceiptCatalogCache::default();
    cache
        .prepare_resume_peers(&project, &StreamId::new("current"))
        .unwrap();
    let mut writer = project.open_writer().unwrap();
    let (_, original) = cache.refresh_with_session(&project, None).unwrap();

    for (model, duplicate) in [
        ("first", false),
        ("second", false),
        ("after-edit", false),
        ("third", false),
        ("third", true),
    ] {
        if model == "after-edit" {
            let source = fs::read_to_string(&path).unwrap();
            fs::write(&path, source.replace("plan-source", "plan-edited")).unwrap();
        }
        let change = SessionEvent::ProviderSessionReplaced {
            primary_provider_session: provider(model),
        };
        push(&mut events, "peer", change);
        writer
            .open_session(peer.clone(), None)
            .unwrap()
            .append_event(events.last().unwrap())
            .unwrap();

        let strict = load_reference_catalog(&project);
        let refreshed = cache.refresh_with_session(&project, None);
        if duplicate {
            let error = strict.err().unwrap();
            assert!(error.contains("provider-third"), "{error}");
            assert_eq!(refreshed.err().unwrap(), error);
            continue;
        }
        let (catalog, digest) = refreshed.unwrap();
        assert_eq!(
            catalog.execution_receipts().collect::<Vec<_>>(),
            strict.unwrap().execution_receipts().collect::<Vec<_>>()
        );
        assert_eq!(digest == original, matches!(model, "first" | "second"));
    }
}

async fn append_compaction(
    project: &Project,
    events: &mut Vec<EventEnvelope<Value>>,
) -> SessionSummary {
    let (source, _) =
        SessionSourceIdentity::from_events(project.project_id().clone(), events, &[]).unwrap();
    let capabilities = ModelCapabilities {
        text_input: true,
        image_input: false,
        streaming: true,
        tool_call: true,
        structured_output: false,
        incremental_input: false,
        usage_reporting: false,
        max_output_tokens: None,
        reasoning_effort: None,
        context_window: 32768,
        capability_mapping_version: CapabilityMappingVersion::new(1),
    };
    let context = RequestAuditRunContext::new(
        RequestAuditBinding::new(
            project.project_id().clone(),
            StreamId::new("session:current"),
        )
        .unwrap(),
        RequestAdapterVersion::new("fixture-read-reuse:1").unwrap(),
    );
    let previous_len = events.len();
    let audit_id = EventId::new(format!("current-{}", events.len() + 1));
    let manifest = crate::legacy_v5_fixture::historical_audit(
        &source,
        audit_id.clone(),
        &context,
        capabilities,
    );
    push(
        events,
        "current",
        SessionEvent::RequestAuditRecorded { manifest },
    );
    let narrative = crate::domain::session::NarrativeSummary::new(
        "Inspect ordinary notes",
        "The ordinary note was inspected.",
        vec![],
        vec!["Continue from the preserved observations.".into()],
    )
    .unwrap();
    let sample = crate::legacy_v5_fixture::historical_sample(&source, audit_id, narrative.clone());
    push(
        events,
        "current",
        SessionEvent::CompactionSampleRecorded { sample },
    );
    let sample_id = events.last().unwrap().event_id.clone();
    persist(project, "current", &events[previous_len..]);
    let state = SessionReducer.reduce(events.clone()).unwrap();
    let facts = load_session_compaction_facts(project, &state, false).unwrap();
    let draft = facts
        .compose_session_summary_draft(
            state.history().items(),
            state.latest_compaction().map(|value| value.summary()),
            32,
            ContextWindowPolicy::for_window(32768),
        )
        .unwrap();
    let compaction = crate::legacy_v5_fixture::legacy_v5_candidate(
        &state,
        draft,
        &facts.context(),
        sample_id,
        narrative,
    );
    compaction.validate_references(&facts.context()).unwrap();
    let summary = compaction.summary().clone();
    push(
        events,
        "current",
        SessionEvent::CompactionCreated { compaction },
    );
    persist(project, "current", &events[events.len() - 1..]);
    summary
}

#[tokio::test]
async fn strict_replay_captures_only_latest_v5_prefix_and_reuses_exact_validation_facts() {
    let root = TemporaryDirectory::new("session-read-summary");
    let project = Project::initialize(root.path()).unwrap();
    let tools = ToolRegistry::for_project(root.path());
    let binding = bind_definition(
        builtin_definition(BuiltinAgentTemplate::TechnicalWriting, &tools.catalog()).unwrap(),
        None,
        None,
    )
    .unwrap();
    let mut events = Vec::new();
    push(
        &mut events,
        "current",
        SessionEvent::StartedWithAgent {
            primary_provider_session: provider("current"),
            binding,
        },
    );
    push(
        &mut events,
        "current",
        SessionEvent::HistoryItemRecorded {
            item: ContentItem::user_text("Inspect ordinary notes"),
        },
    );
    push(
        &mut events,
        "current",
        SessionEvent::HistoryItemRecorded {
            item: ContentItem::assistant_text("Recorded neutral observation. ".repeat(100)),
        },
    );
    persist(&project, "current", &events);
    let earlier = append_compaction(&project, &mut events).await;
    push(
        &mut events,
        "current",
        SessionEvent::HistoryItemRecorded {
            item: ContentItem::assistant_text("Further recorded neutral observation. ".repeat(100)),
        },
    );
    persist(&project, "current", &events[events.len() - 1..]);
    let latest = append_compaction(&project, &mut events).await;
    assert_eq!(earlier.schema_version(), 5);
    assert_eq!(latest.schema_version(), 5);
    // A historical source can end at any event, including a nested audit.
    let mut prefixes = crate::domain::canonical_json::CanonicalArrayHasher::new();
    for (index, event) in events.iter().enumerate() {
        prefixes.push_event(event).unwrap();
        assert_eq!(
            prefixes.finish(),
            crate::domain::canonical_json::canonical_array_hash(&events[..=index]).unwrap()
        );
    }
    let mut projection = SessionProjection::replay_project_verified(
        project.project_id().clone(),
        &events,
        &[],
        || Ok(crate::domain::research::ResearchReferenceCatalog::default()),
        &crate::adapters::artifact_store::LocalArtifactStore::for_project(&project),
    )
    .unwrap();
    let (current_source, strict) =
        SessionSourceIdentity::from_events(project.project_id().clone(), &events, &[]).unwrap();
    assert_eq!(projection.state(), &strict);
    assert_eq!(projection.current_source(), Some(&current_source));
    assert!(projection.compaction_source_for(&earlier).is_none());
    let captured = projection.compaction_source_for(&latest).unwrap();
    assert_eq!(
        captured.source(),
        latest.task_references().unwrap().source()
    );
    let boundary = captured.source().watermark().get() as usize;
    let (historical_source, _) =
        SessionSourceIdentity::from_events(project.project_id().clone(), &events[..boundary], &[])
            .unwrap();
    assert_eq!(captured.source(), &historical_source);
    let id = StreamId::new("current");
    let mut cache = SessionReceiptCatalogCache::default();
    let read =
        ProjectReadContext::load(&project, &mut cache, Some((&id, projection.state()))).unwrap();
    for summary in [&earlier, &latest] {
        for cached in [None, projection.compaction_source_for(summary)] {
            summary
                .validate_references(
                    &load_resume_compaction_facts(&project, summary, &read, cached)
                        .unwrap()
                        .context(),
                )
                .unwrap();
            summary
                .validate_references(
                    &load_historical_session_compaction_facts(&project, summary, &read, cached)
                        .unwrap()
                        .context(),
                )
                .unwrap();
        }
    }
    let baseline = load_session_compaction_facts(&project, projection.state(), false).unwrap();
    let cached = load_session_compaction_facts_from_read(
        &project,
        projection.state(),
        projection.current_source(),
        &read,
    )
    .unwrap();
    assert_eq!(
        cached.task_source().unwrap(),
        baseline.task_source().unwrap()
    );
    assert_eq!(
        cached
            .compose_session_summary_draft(
                projection.state().history().items(),
                Some(&latest),
                32,
                ContextWindowPolicy::for_window(32768)
            )
            .unwrap(),
        baseline
            .compose_session_summary_draft(
                projection.state().history().items(),
                Some(&latest),
                32,
                ContextWindowPolicy::for_window(32768)
            )
            .unwrap()
    );
    for change in ["prefix", "unknown_event"] {
        let mut changed = events.clone();
        if change == "prefix" {
            changed[1].payload["item"]["text"] = json!("Rewritten ordinary note goal");
        } else {
            changed[1].event_type = crate::domain::events::EventType::new("unknown.session.fact");
        }
        assert!(
            SessionProjection::replay_project_verified(
                project.project_id().clone(),
                &changed,
                &[],
                || Ok(crate::domain::research::ResearchReferenceCatalog::default()),
                &crate::adapters::artifact_store::LocalArtifactStore::for_project(&project),
            )
            .is_err(),
            "{change}"
        );
    }
    push(
        &mut events,
        "current",
        SessionEvent::HistoryItemRecorded {
            item: ContentItem::assistant_text("A later durable observation."),
        },
    );
    let suffix = events.last().unwrap().clone();
    persist(&project, "current", std::slice::from_ref(&suffix));
    projection
        .ingest_durable_verified(
            vec![suffix],
            &crate::adapters::artifact_store::LocalArtifactStore::for_project(&project),
        )
        .unwrap();
    assert!(projection.current_source().is_none());
    assert!(projection.compaction_source_for(&latest).is_some());
    assert_eq!(projection.state(), &SessionReducer.reduce(events).unwrap());
    let read =
        ProjectReadContext::load(&project, &mut cache, Some((&id, projection.state()))).unwrap();
    let refreshed = load_session_compaction_facts_from_read(
        &project,
        projection.state(),
        projection.current_source(),
        &read,
    )
    .unwrap();
    assert_ne!(refreshed.task_source().unwrap(), &current_source);
    latest
        .validate_references(
            &load_resume_compaction_facts(
                &project,
                &latest,
                &read,
                projection.compaction_source_for(&latest),
            )
            .unwrap()
            .context(),
        )
        .unwrap();
}
