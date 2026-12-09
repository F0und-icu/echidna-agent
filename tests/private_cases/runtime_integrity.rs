use crate::adapters::artifact_store::LocalArtifactStore;
use crate::adapters::project_event_store::Project;
use crate::ports::artifact::ArtifactStore;
use crate::support::TemporaryDirectory;

#[test]
fn artifact_pages_reuse_verification_but_detect_same_length_rewrites() {
    let root = TemporaryDirectory::new("verified-artifact-pages");
    let project = Project::initialize(root.path()).unwrap();
    let store = LocalArtifactStore::for_project(&project);
    let bytes = vec![b'a'; 256 * 1024];
    let blob = store.publish_bytes(&bytes).unwrap().blob_id;
    let first = store.read_artifact_range(&blob, 0, 16).unwrap();
    let next = store.read_artifact_range(&blob, 128 * 1024, 16).unwrap();
    assert_eq!(first, next);
    assert_eq!(next.0, vec![b'a'; 16]);
    let path = root
        .path()
        .join(".echidna/artifacts/blobs/sha256")
        .join(blob.as_str());
    let mut changed = bytes;
    changed[0] = b'b';
    std::fs::write(path, changed).unwrap();
    assert!(store.read_artifact_range(&blob, 128 * 1024, 16).is_err());
}

#[test]
fn blob_batch_preserves_order_conflicts_and_existing_name_recovery() {
    use sha2::{Digest, Sha256};
    use std::io::Write;

    let root = TemporaryDirectory::new("blob-batch-publication");
    let project = Project::initialize(root.path()).unwrap();
    let store = LocalArtifactStore::for_project(&project);
    let blobs = root.path().join(".echidna/artifacts/blobs/sha256");
    let first = b"first batch blob";
    let second = b"second batch blob";
    let results = store.publish_bytes_batch(&[first, second, first]).unwrap();
    assert_eq!(results.len(), 3);
    assert_eq!(results[0].blob_id, results[2].blob_id);
    assert_ne!(results[0].blob_id, results[1].blob_id);
    assert!(!results[0].already_present);
    assert!(!results[1].already_present);
    assert!(results[2].already_present);
    assert_eq!(store.read_blob(&results[0].blob_id).unwrap(), first);
    assert_eq!(store.read_blob(&results[1].blob_id).unwrap(), second);

    let orphan = b"orphan before a batch failure";
    let conflict = b"expected conflict blob";
    let conflict_path = blobs.join(format!("{:x}", Sha256::digest(conflict)));
    std::fs::write(&conflict_path, b"different bytes").unwrap();
    assert!(store.publish_bytes_batch(&[orphan, conflict]).is_err());
    let recovered = store.publish_bytes(orphan).unwrap();
    assert!(recovered.already_present);
    assert_eq!(store.read_blob(&recovered.blob_id).unwrap(), orphan);

    // Another publisher has synced the file and linked its final name but has
    // not yet completed its directory barrier. An observer must verify that
    // existing name and finish its own barrier before returning success.
    let racing = b"linked before the original publisher finishes";
    let destination = blobs.join(format!("{:x}", Sha256::digest(racing)));
    let temporary = blobs.join("race-staged-file");
    let (linked_tx, linked_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let mut file = std::fs::File::create(&temporary).unwrap();
        file.write_all(racing).unwrap();
        file.sync_all().unwrap();
        drop(file);
        std::fs::hard_link(&temporary, destination).unwrap();
        linked_tx.send(()).unwrap();
        done_rx.recv().unwrap();
        std::fs::remove_file(temporary).unwrap();
    });
    linked_rx.recv().unwrap();
    let observed = store.publish_bytes(racing).unwrap();
    assert!(observed.already_present);
    assert_eq!(store.read_blob(&observed.blob_id).unwrap(), racing);
    done_tx.send(()).unwrap();
    worker.join().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let original = std::fs::metadata(&blobs).unwrap().permissions();
        std::fs::set_permissions(&blobs, std::fs::Permissions::from_mode(0o300)).unwrap();
        let directory_openable = std::fs::File::open(&blobs).is_ok();
        let existing_single = store.publish_bytes(first);
        let existing_batch = store.publish_bytes_batch(&[first]);
        let new_single = store.publish_bytes(b"directory sync failure control");
        std::fs::set_permissions(&blobs, original).unwrap();
        if directory_openable {
            eprintln!(
                "directory permission failure control unavailable to this privileged account"
            );
            assert!(existing_single.is_ok());
            assert!(existing_batch.is_ok());
            assert!(new_single.is_ok());
        } else {
            assert!(existing_single.is_err());
            assert!(existing_batch.is_err());
            assert!(new_single.is_err());
        }
    }
    assert!(std::fs::read_dir(blobs).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".tmp")
    }));
}

#[test]
fn resume_checks_current_sources_without_auditing_retired_requests() {
    use crate::app::session::SessionProjection;
    use crate::domain::{
        artifacts::BlobId, events::EventEnvelope, project::ProjectId,
        research::ResearchReferenceCatalog,
    };
    use crate::ports::artifact::StoredBlob;
    use serde_json::Value;
    use std::{collections::BTreeSet, fs, path::Path, sync::Mutex};

    struct Reads<'a> {
        store: &'a LocalArtifactStore,
        ids: Mutex<BTreeSet<BlobId>>,
    }
    impl ArtifactStore for Reads<'_> {
        type Error = String;
        fn read_blob(&self, id: &BlobId) -> Result<Vec<u8>, String> {
            self.ids.lock().unwrap().insert(id.clone());
            self.store.read_blob(id).map_err(|e| e.to_string())
        }
        fn publish_bytes(&self, _: &[u8]) -> Result<StoredBlob, String> {
            panic!("recovery must not publish Blobs")
        }
        fn publish_file(&self, _: &Path) -> Result<StoredBlob, String> {
            panic!("recovery must not publish Blobs")
        }
    }
    let root = TemporaryDirectory::new("resume-recent-proof");
    let project = Project::initialize(root.path()).unwrap();
    let store = LocalArtifactStore::for_project(&project);
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/task_context_proof_v2");
    let manifest: Value =
        serde_json::from_slice(&fs::read(fixture.join("manifest.json")).unwrap()).unwrap();
    let mut events = Vec::<EventEnvelope<Value>>::new();
    for (path, hash) in manifest["files"].as_object().unwrap() {
        let bytes = fs::read(fixture.join("blobs").join(hash.as_str().unwrap())).unwrap();
        if path.starts_with(".echidna/artifacts/blobs/sha256/") {
            store.publish_bytes(&bytes).unwrap();
        } else if path.ends_with("/events.jsonl") {
            events = std::str::from_utf8(&bytes)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
        }
    }
    let id = ProjectId::new(manifest["project_id"].as_str().unwrap());
    let reads = Reads {
        store: &store,
        ids: Mutex::new(BTreeSet::new()),
    };
    let started = std::time::Instant::now();
    let full = SessionProjection::replay_project_verified(
        id.clone(),
        &events,
        &[],
        || Ok(ResearchReferenceCatalog::default()),
        &reads,
    )
    .unwrap();
    let full_elapsed = started.elapsed();
    let started = std::time::Instant::now();
    let state = crate::domain::session::SessionReducer
        .reduce(events.iter().cloned())
        .unwrap();
    let reduced_elapsed = started.elapsed();
    assert_eq!(&state, full.state());
    eprintln!(
        "fixture events={} requests={} full={full_elapsed:?} state={reduced_elapsed:?}",
        events.len(),
        state.request_audits().len(),
    );
    let full_reads = std::mem::take(&mut *reads.ids.lock().unwrap());
    let recent = SessionProjection::replay_for_resume(
        id.clone(),
        &events,
        &[],
        || Ok(ResearchReferenceCatalog::default()),
        &reads,
    )
    .unwrap();
    assert_eq!(full.state(), recent.state());
    let (source, _) =
        crate::domain::session::SessionSourceIdentity::from_events(id.clone(), &events, &[])
            .unwrap();
    assert_eq!(full.current_source(), Some(&source));
    assert_eq!(recent.current_source(), Some(&source));
    assert_eq!(
        full.task_source_identity(
            id.clone(),
            0,
            crate::domain::session::SessionSourceIdentity::project_hash_for_events(&[]).unwrap()
        )
        .unwrap(),
        source
    );
    assert_eq!(
        recent
            .task_source_identity(
                id.clone(),
                0,
                crate::domain::session::SessionSourceIdentity::project_hash_for_events(&[])
                    .unwrap()
            )
            .unwrap(),
        source
    );
    assert_eq!(full.task_source_events(), recent.task_source_events());
    assert!(recent.task_source_events().len() < events.len());
    let recent_reads = std::mem::take(&mut *reads.ids.lock().unwrap());
    let old = full_reads
        .difference(&recent_reads)
        .next()
        .expect("Resume must omit retired request Blobs");
    let blobs = root.path().join(".echidna/artifacts/blobs/sha256");
    fs::remove_file(blobs.join(old.as_str())).unwrap();
    assert!(
        SessionProjection::replay_for_resume(
            id.clone(),
            &events,
            &[],
            || Ok(ResearchReferenceCatalog::default()),
            &reads
        )
        .is_ok()
    );
    assert!(
        SessionProjection::replay_project_verified(
            id.clone(),
            &events,
            &[],
            || Ok(ResearchReferenceCatalog::default()),
            &reads
        )
        .is_err()
    );
    let capture = &recent
        .state()
        .latest_task_context_selection()
        .unwrap()
        .1
        .capture_blob;
    fs::remove_file(blobs.join(capture.as_str())).unwrap();
    assert!(
        SessionProjection::replay_for_resume(
            id,
            &events,
            &[],
            || Ok(ResearchReferenceCatalog::default()),
            &reads
        )
        .is_err()
    );
}
