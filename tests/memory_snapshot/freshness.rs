//! Explicit hash requests verify bytes; metadata-only snapshots remain cheap.

use super::measurement::{cache_contents, git_fixture};
use super::*;
use std::fs::FileTimes;
use std::path::Path;

fn replace_same_metadata(path: &Path) {
    let before = fs::metadata(path).unwrap();
    fs::write(path, "alpha=11\n").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(FileTimes::new().set_modified(before.modified().unwrap()))
        .unwrap();
    let after = fs::metadata(path).unwrap();
    assert_eq!(before.len(), after.len());
    assert_eq!(before.modified().unwrap(), after.modified().unwrap());
}

async fn inspect(root: &Path, paths: Value) -> Value {
    // Recreate the Registry on every call: no prior in-memory state is required.
    let tools = ToolRegistry::for_project(root);
    let outcome = execute(
        &tools,
        "freshness",
        "inspect_project",
        json!({"hash_paths":paths}),
    )
    .await;
    assert_eq!(outcome.result.status, ToolResultStatus::Succeeded);
    outcome.result.output
}

#[tokio::test]
async fn filesystem_snapshot_detects_git_initialized_in_ancestor() {
    let temp = TemporaryDirectory::new("snapshot-new-ancestor-git");
    let child = temp.path().join("project");
    fs::create_dir(&child).unwrap();
    let project = Project::initialize(&child).unwrap();
    fs::write(child.join("tracked.txt"), "fixture\n").unwrap();

    let first = inspect(project.root(), json!([])).await;
    assert_eq!(
        first["snapshot"]["source_fingerprint"]["kind"],
        "filesystem"
    );
    let hit = inspect(project.root(), json!([])).await;
    assert_eq!(hit["status"], "hit");

    git_fixture(temp.path(), &["init", "--quiet"]);
    git_fixture(temp.path(), &["add", "--", "project/tracked.txt"]);
    git_fixture(temp.path(), &["commit", "--quiet", "-m", "fixture"]);
    let after_init = inspect(project.root(), json!([])).await;
    assert_eq!(after_init["snapshot"]["source_fingerprint"]["kind"], "git");
    assert_eq!(after_init["status"], "full_rebuild");
    let git_hit = inspect(project.root(), json!([])).await;
    assert_eq!(git_hit["status"], "hit");
}

#[tokio::test]
async fn snapshot_respects_external_git_directory() {
    const CHILD_ROOT: &str = "ECHIDNA_SNAPSHOT_GIT_TEST_ROOT";
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        let root = std::path::PathBuf::from(root);
        let output = inspect(&root, json!([])).await;
        assert_eq!(output["snapshot"]["source_fingerprint"]["kind"], "git");
        return;
    }

    let temp = TemporaryDirectory::new("snapshot-external-git");
    let worktree = temp.path().join("project");
    let repository = temp.path().join("repository");
    fs::create_dir(&worktree).unwrap();
    fs::create_dir(&repository).unwrap();
    Project::initialize(&worktree).unwrap();
    fs::write(repository.join("tracked.txt"), "fixture\n").unwrap();
    git_fixture(&repository, &["init", "--quiet"]);
    git_fixture(&repository, &["add", "--", "tracked.txt"]);
    git_fixture(&repository, &["commit", "--quiet", "-m", "fixture"]);
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "freshness::snapshot_respects_external_git_directory",
        ])
        .env(CHILD_ROOT, &worktree)
        .env("GIT_DIR", repository.join(".git"))
        .env("GIT_WORK_TREE", &worktree)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn entry<'a>(output: &'a Value, path: &str) -> &'a Value {
    output["file_manifest"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["relative_path"] == path)
        .unwrap()
}

async fn changed_case(case: &str) {
    let (_temp, project) = initialized_project(case);
    let root = project.root();
    let path = if case == "memory" {
        ".echidna/memory/core.md"
    } else {
        "source.txt"
    };
    fs::create_dir_all(root.join(".echidna/memory")).unwrap();
    fs::write(root.join(path), "alpha=10\n").unwrap();
    if case.starts_with("git") {
        fs::write(root.join("anchor.txt"), "anchor\n").unwrap();
        git_fixture(root, &["init", "--quiet"]);
        git_fixture(root, &["add", "--", "anchor.txt"]);
        if case != "git_untracked" {
            if case == "git_dirty" {
                fs::write(root.join(path), "alpha=09\n").unwrap();
            }
            git_fixture(root, &["add", "--", path]);
        }
        git_fixture(root, &["commit", "--quiet", "-m", "fixture"]);
        if case == "git_dirty" {
            fs::write(root.join(path), "alpha=10\n").unwrap();
        }
    }
    let first = inspect(root, json!([path])).await;
    let old_hash = blake3::hash(b"alpha=10\n").to_hex().to_string();
    assert_eq!(entry(&first, path)["blake3"], old_hash);
    replace_same_metadata(&root.join(path));
    if case == "filesystem_rebuild" {
        fs::write(root.join("new.txt"), "unrelated metadata change\n").unwrap();
    }
    let result = inspect(root, json!([path, format!("./{path}"), path])).await;
    assert_eq!(
        entry(&result, path)["blake3"],
        blake3::hash(b"alpha=11\n").to_hex().to_string(),
        "{case}"
    );
    assert_eq!(result["hashed_paths"], json!([path]));
    assert_eq!(
        result["status"],
        if matches!(case, "git_clean" | "filesystem_rebuild") {
            "full_rebuild"
        } else {
            "incremental_refresh"
        }
    );
    assert_eq!(
        result["snapshot"]["source_fingerprint"] == first["snapshot"]["source_fingerprint"],
        !matches!(case, "git_clean" | "filesystem_rebuild")
    );
    let persisted: Value =
        serde_json::from_slice(&fs::read(root.join(".echidna/cache/file-manifest.json")).unwrap())
            .unwrap();
    assert_eq!(persisted, result["file_manifest"]);
    assert_eq!(result["omitted_entries"], 0);
    let bytes = cache_contents(root);
    let warm = inspect(root, json!([path])).await;
    assert_eq!(warm["status"], "hit");
    assert_eq!(warm["hashed_paths"], json!([path]));
    assert_eq!(entry(&warm, path), entry(&result, path));
    assert_eq!(cache_contents(root), bytes);
}

#[tokio::test]
async fn oversized_manifest_keeps_explicit_hashes_and_the_complete_cache() {
    let (_temp, project) = initialized_project("bounded-inspection");
    let root = project.root();
    let paths = (0..300)
        .map(|i| format!("source-{i:03}.txt"))
        .collect::<Vec<_>>();
    for path in &paths {
        fs::write(root.join(path), "test").unwrap();
    }
    let tools = ToolRegistry::for_project(root);
    let limit = tools
        .specs()
        .into_iter()
        .find(|spec| spec.name.as_str() == "inspect_project")
        .unwrap()
        .output_policy
        .max_bytes;
    let last = paths.last().unwrap();
    let hashed = inspect(root, json!([last, last])).await;
    let persisted: Value =
        serde_json::from_slice(&fs::read(root.join(".echidna/cache/file-manifest.json")).unwrap())
            .unwrap();
    let count = persisted["entries"].as_array().unwrap().len();
    assert!(count >= paths.len());
    assert!(serde_json::to_vec(&hashed).unwrap().len() <= limit);
    assert_eq!(hashed["snapshot"]["file_count"], count);
    assert_eq!(hashed["omitted_entries"], count - 1);
    assert_eq!(hashed["hashed_paths"], json!([last]));
    assert_eq!(
        hashed["file_manifest"]["entries"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        entry(&hashed, last)["blake3"],
        blake3::hash(b"test").to_hex().to_string()
    );
    let cache = cache_contents(root);
    let metadata = inspect(root, json!([])).await;
    assert_eq!(metadata["status"], "hit");
    assert_eq!(metadata["omitted_entries"], count);
    assert_eq!(metadata["file_manifest"]["entries"], json!([]));
    assert_eq!(cache_contents(root), cache);

    let oversized = execute(
        &tools,
        "all",
        "inspect_project",
        json!({"hash_paths":paths}),
    )
    .await;
    assert_eq!(oversized.result.status, ToolResultStatus::Failed);
    assert_eq!(
        oversized.result.output["error_code"],
        "snapshot_output_exceeds_budget"
    );
}

#[tokio::test]
async fn explicit_hash_revalidates_same_metadata_on_cache_hit() {
    for case in ["filesystem", "git_dirty", "git_untracked", "memory"] {
        changed_case(case).await;
    }
}

#[tokio::test]
async fn explicit_hash_revalidates_same_metadata_on_rebuild() {
    for case in ["filesystem_rebuild", "git_clean"] {
        changed_case(case).await;
    }
}

#[tokio::test]
async fn metadata_only_reuse_does_not_claim_explicit_hash_work() {
    let (_temp, project) = initialized_project("metadata-only");
    let root = project.root();
    fs::write(root.join("source.txt"), "alpha=10\n").unwrap();
    fs::write(root.join("other.txt"), "unrequested\n").unwrap();
    let first = inspect(root, json!(["source.txt"])).await;
    assert!(entry(&first, "other.txt")["blake3"].is_null());
    let cache = cache_contents(root);
    replace_same_metadata(&root.join("source.txt"));
    let cheap = inspect(root, json!([])).await;
    assert_eq!(cheap["status"], "hit");
    assert_eq!(cheap["hashed_paths"], json!([]));
    assert_eq!(cache_contents(root), cache);
    let explicit = inspect(root, json!(["source.txt"])).await;
    assert_ne!(
        entry(&explicit, "source.txt")["blake3"],
        entry(&cheap, "source.txt")["blake3"]
    );
    assert!(entry(&explicit, "other.txt")["blake3"].is_null());
}

#[tokio::test]
async fn invalid_explicit_hashes_do_not_publish_partial_cache() {
    let (_temp, project) = initialized_project("invalid-hash");
    let root = project.root();
    fs::write(root.join("source.txt"), "alpha=10\n").unwrap();
    fs::create_dir(root.join("directory")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("source.txt"), root.join("link")).unwrap();
    inspect(root, json!(["source.txt"])).await;
    let cache = cache_contents(root);
    replace_same_metadata(&root.join("source.txt"));
    let mut paths = vec!["missing.txt", "directory", "../source.txt"];
    #[cfg(unix)]
    paths.push("link");
    for path in paths {
        let tools = ToolRegistry::for_project(root);
        let outcome = execute(
            &tools,
            "invalid",
            "inspect_project",
            json!({"hash_paths":["source.txt", path]}),
        )
        .await;
        assert_eq!(outcome.result.status, ToolResultStatus::Failed);
        assert_eq!(cache_contents(root), cache);
    }
}
