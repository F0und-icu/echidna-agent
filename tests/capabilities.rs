//! Black-box offline capability contract, one process per query.
#[path = "support/provider_config.rs"]
mod provider_config;
mod support;

use echidna::adapters::project_event_store::Project;
use rusqlite::Connection;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use support::TemporaryDirectory;
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

const ORIGINAL: &str = "Invoice A-017\nTotal CNY 108.00\n";
fn revision() -> String {
    format!("{:x}", Sha256::digest(ORIGINAL))
}
fn stamp(seconds: i64) -> String {
    (OffsetDateTime::now_utc() + Duration::seconds(seconds))
        .format(&Rfc3339)
        .unwrap()
}
fn event(id: &str, at: &str, claim: Value) -> Value {
    json!({"event_id":id,"observed_at":at,"source_ref":format!("check/{id}"),"claim":claim})
}
fn binding(model: &Value, version: &str, at: &str) -> Value {
    event(
        version,
        at,
        json!({"kind":"binding","model":model["subject_id"],
        "identity":{"vendor":"local","canonical_id":"paper","version":version}}),
    )
}
fn field(id: &str, total: &str, seconds: i64) -> Value {
    event(
        id,
        &stamp(seconds),
        json!({"kind":"field","document":"A-017","revision":revision(),
            "field":"total_cny","location":"page-1/total","basis":"independent_check","value":total}),
    )
}

struct Office {
    _temp: TemporaryDirectory,
    path: PathBuf,
    feed: Value,
}

impl Office {
    fn new() -> Self {
        let temp = TemporaryDirectory::new("capability");
        let project = Project::initialize(temp.path()).unwrap();
        let path = project.root().to_path_buf();
        fs::write(
            path.join("provider.toml"),
            provider_config::fixture()
                .replace("fixture-vision-model", "paper")
                .replace("fixture-text-model", "paper")
                .replace("32768", "272000")
                .replace("16384", "272000"),
        )
        .unwrap();
        fs::write(path.join("invoice.txt"), ORIGINAL).unwrap();
        let feed = json!({"schema_version":1,"scope_id":project.project_id().as_str(),
            "documents":[{"id":"A-017","name":"Invoice A-017","path":"invoice.txt"}],
            "activities":[{"id":"amount","name":"Invoice total","document":"A-017","field":"total_cny",
                "modality":"image","condition":"electronic","output":"Amount and currency",
                "acceptance":"Match the printed total","rule_version":"v1"}],
            "evidence":[]});
        Self {
            _temp: temp,
            path,
            feed,
        }
    }

    fn db(&self) -> PathBuf {
        self.path.join(".echidna/capabilities/index.sqlite3")
    }
    fn source(&self) -> PathBuf {
        self.path.join(".echidna/capabilities/sources.json")
    }
    fn save(&self) {
        fs::create_dir_all(self.source().parent().unwrap()).unwrap();
        fs::write(self.source(), serde_json::to_vec(&self.feed).unwrap()).unwrap();
    }
    fn add(&mut self, item: Value) {
        self.feed["evidence"].as_array_mut().unwrap().push(item);
    }
    fn cli(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_echidna"));
        cmd.current_dir(&self.path)
            .args(["--config", "provider.toml"]);
        cmd
    }
    fn query(&self, args: &[&str]) -> Value {
        let output = self.cli().arg("capabilities").args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }
    fn view(&self) -> Value {
        self.query(&[])
    }
    fn detail(&self, id: &str) -> Value {
        self.query(&["--subject", id])
    }
    fn base(&self, listener: &TcpListener) {
        let config = fs::read_to_string(self.path.join("provider.toml"))
            .unwrap()
            .replace(
                "127.0.0.1:1/",
                &format!("{}/", listener.local_addr().unwrap()),
            )
            .replace(
                "credential_ref = \"CYBER_AGENT_VISION_API_KEY\"",
                "api_key = \"offline-catalog-only\"",
            );
        fs::write(self.path.join("provider.toml"), config).unwrap();
    }
    fn catalog(&self, listener: &TcpListener, status: u16, body: Value) {
        let child = self
            .cli()
            .args(["auth", "models", "--provider", "vision"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(&stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with("GET /v1/models "));
        while line != "\r\n" {
            line.clear();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        }
        let body = body.to_string();
        write!(stream,"HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(
            output.status.success(),
            status == 200 && !body.contains("has_more"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

fn get<'a>(view: &'a Value, name: &str) -> &'a Value {
    view["subjects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| {
            s["subject_id"] == name
                || (s["data"]["provider"] == name && s["data"]["config_id"].is_string())
        })
        .unwrap()
}

#[test]
fn a01_a02_a11_explicit_catalog_never_overwrites_a_complete_page_with_partial_data() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut office = Office::new();
    office.base(&listener);
    office.catalog(
        &listener,
        200,
        json!({"data":[{"id":"paper"},{"id":"other","context_window":520000}]}),
    );
    let view = office.view();
    let m = get(&view, "vision");
    assert_eq!(m["data"]["configured"]["image_input"], true);
    assert!(m["data"]["declared"]["input_modalities"].is_null());
    assert!(
        m["unknown"]
            .as_array()
            .unwrap()
            .iter()
            .any(|u| u["field"] == "input_modalities" && u["reason"] == "missing")
    );
    office.add(event(
        "success",
        &stamp(-2),
        json!({"kind":"service","outcome":"success","model":m["subject_id"]}),
    ));
    office.save();
    office.catalog(&listener, 403, json!({"error":"catalog only"}));
    let seen = office.view();
    let model = get(&seen, "vision");
    assert_eq!(model["data"]["catalog"]["state"], "unreadable");
    assert_eq!(model["state"], "recent_success");
    office.catalog(
        &listener,
        200,
        json!({"data":[{"id":"first-page"}],"has_more":true}),
    );
    let partial = office.view();
    assert_eq!(
        get(&partial, "vision")["data"]["catalog"]["complete_at"],
        m["data"]["catalog"]["complete_at"]
    );
    assert!(
        partial["subjects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["display_name"] == "other")
    );
    assert!(!partial.to_string().contains("first-page"));
    assert!(!partial.to_string().contains("offline-catalog-only"));
    assert!(!partial.to_string().contains("127.0.0.1"));
}

#[test]
fn a03_a06_a10_a15_isolated_channels_expiry_latency_and_no_network() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut office = Office::new();
    office.base(&listener);
    let start = office.view();
    let id = &get(&start, "primary")["subject_id"];
    let old = event(
        "earlier",
        &stamp(-1700),
        json!({"kind":"service","model":id,"outcome":"success","latency_ms":75}),
    );
    office.add(old.clone());
    office.save();
    let first = office.view();
    assert_eq!(get(&first, "primary")["state"], "unconfirmed");
    let service = &get(&first, "primary")["data"]["service"];
    assert_eq!(service["last_success"], old["observed_at"]);
    assert_eq!(service["last"]["outcome"], "success");
    assert!(
        get(&first, "primary")["unknown"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["reason"] == "stale")
    );
    let mut limit = event(
        "quota",
        &stamp(-10),
        json!({"kind":"service","model":id,"outcome":"rate_limited","latency_ms":1080}),
    );
    limit["valid_until"] = stamp(120).into();
    office.add(limit);
    office.add(event(
        "late",
        &stamp(-1800),
        json!({"kind":"service","model":id,"outcome":"failed"}),
    ));
    office.save();
    let after = office.view();
    let primary = get(&after, "primary");
    assert_eq!(primary["state"], "rate_limited");
    assert_eq!(primary["revision"], get(&first, "primary")["revision"]);
    assert_eq!(primary["data"]["service"]["last_latency_ms"], 1080);
    assert_eq!(primary["data"]["service"]["previous_latency_ms"], 75);
    assert_eq!(get(&after, "vision")["state"], "unconfirmed");
    assert_eq!(
        get(&after, "activity:amount")["data"]["quality"]["outputs"],
        0
    );
    assert_eq!(primary["data"]["public"], json!([]));
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn a04_a12_revision_conflict_correction_and_why() {
    let mut o = Office::new();
    o.add(field("one", "108.00", -15));
    o.add(field("two", "128.00", -10));
    o.save();
    let view = o.detail("document:A-017");
    let doc = get(&view, "document:A-017");
    assert_eq!(doc["state"], "conflict");
    assert!(doc["data"]["fields"]["total_cny"]["value"].is_null());
    assert_eq!(view["evidence"].as_array().unwrap().len(), 2);
    let mut correction = field("corrected", "108.00", -3);
    correction["supersedes"] = "two".into();
    o.add(correction);
    o.save();
    let resolved = o.query(&["--since", "1", "--subject", "document:A-017"]);
    assert_eq!(resolved["changes"][0]["before"]["state"], "conflict");
    assert_eq!(resolved["changes"][0]["after"]["state"], "confirmed");
    assert_eq!(resolved["evidence"][1]["freshness"], "superseded");
    fs::write(o.path.join("invoice.txt"), "Invoice v2, total 120").unwrap();
    let next = o.view();
    assert_eq!(get(&next, "document:A-017")["state"], "unverified");
    assert!(!next.to_string().contains("108.00"));
    let history = o.detail("document:A-017");
    assert_eq!(history["evidence"][0]["claim"]["value"], "108.00");
    assert_eq!(history["evidence"][0]["freshness"], "revision_changed");
    let stable = o.query(&["--since", &next["generation"].to_string()]);
    assert_eq!(stable["changes"], json!([]));
    assert_eq!(stable["generation"], next["generation"]);
}

#[test]
fn a05_a07_a08_a09_cohorts_are_revision_scoped_and_count_deliveries_once() {
    let mut o = Office::new();
    let start = o.view();
    let model = get(&start, "primary");
    o.add(binding(model, "r1", &stamp(-600)));
    o.add(field("total", "108.00", -500));
    o.add(event(
        "spec",
        &stamp(-400),
        json!({"kind":"public","identity":{"vendor":"local","canonical_id":"paper","version":"r1"},
        "metric":"Review","condition":"Public reference data","result":"37/50"}),
    ));
    o.save();
    let r1 = o.view();
    let model = get(&r1, "primary");
    assert_eq!(model["data"]["public"].as_array().unwrap().len(), 1);
    let target = json!({"model":model["subject_id"],"revision":model["revision"],"config_id":model["data"]["config_id"]});
    let checked = stamp(-120);
    let delivery = |i: usize| {
        event(
            &format!("delivery-{i}"),
            &checked,
            json!({"kind":"sample",
        "sample_id":format!("invoice-{i}"),"attribution":target,"activity":"amount",
        "document":"A-017","revision":revision(),"rule_version":"v1","condition":"electronic",
        "basis":if i<20 {"independent_check"} else {"model_output"},
        "schema_valid":i<98,"correct":(i<20).then_some(i<15)}),
        )
    };
    for i in 0..100 {
        o.add(delivery(i));
    }
    for _ in 0..10 {
        o.add(delivery(5));
    }
    o.save();
    let first = o.detail("activity:amount");
    let metrics = &get(&first, "activity:amount")["data"]["quality"];
    assert_eq!(metrics["outputs"], 100);
    assert_eq!(metrics["schema_valid"], 98);
    assert_eq!(metrics["checked"], 20);
    assert_eq!(metrics["correct_among_checked"], 15);
    assert_eq!(metrics["correct_bounds"], json!([15, 95]));
    assert_eq!(metrics["coverage"], 0.2);
    assert_eq!(metrics["unreviewed"], 80);
    assert!(metrics["accuracy_all"].is_null());
    assert_eq!(first["evidence"].as_array().unwrap().len(), 101);
    assert_eq!(first["generation"], o.view()["generation"]);
    let mut correction = delivery(16);
    correction["event_id"] = "verified-16".into();
    correction["source_ref"] = "original/16".into();
    correction["supersedes"] = "delivery-16".into();
    correction["observed_at"] = stamp(-3).into();
    correction["claim"]["correct"] = true.into();
    correction["claim"]
        .as_object_mut()
        .unwrap()
        .remove("schema_valid");
    o.add(correction);
    o.save();
    let fixed = o.view();
    let data = &get(&fixed, "activity:amount")["data"];
    assert_eq!(data["quality"]["checked"], 20);
    assert_eq!(data["quality"]["correct_among_checked"], 16);
    assert_eq!(data["quality"]["schema_valid"], 98);
    assert_eq!(data["quality"]["schema_known"], 100);
    assert_eq!(data["quality"]["last_sample"], metrics["last_sample"]);
    assert_eq!(data["quality"]["correct_bounds"], json!([16, 96]));
    assert_eq!(data["models"][0]["quality"]["outputs"], 100);
    assert_eq!(data["models"][1]["quality"]["outputs"], 0);
    o.add(binding(model, "r2", &stamp(-1)));
    o.save();
    let new = o.view();
    assert_eq!(get(&new, "primary")["data"]["public"], json!([]));
    let version = o.detail(model["subject_id"].as_str().unwrap());
    assert_eq!(version["evidence"][0]["freshness"], "current");
    assert_eq!(version["evidence"][1]["freshness"], "superseded");
    assert_eq!(
        get(&new, "activity:amount")["data"]["models"][0]["quality"]["outputs"],
        0
    );
    assert_eq!(
        get(&new, "activity:amount")["data"]["other_cohorts"][0]["applicability"],
        "mismatch"
    );
    assert_eq!(
        get(&new, "document:A-017")["data"]["fields"]["total_cny"]["value"],
        "108.00"
    );
}

#[test]
fn a13_a14_private_sources_cannot_return_via_history_or_another_scope() {
    let mut o = Office::new();
    o.add(field("private", "108.00", -10));
    o.save();
    let first = o.view();
    let mut chat = o
        .cli()
        .arg("chat")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    chat.stdin
        .take()
        .unwrap()
        .write_all(b"/capabilities document:A-017\n/exit\n")
        .unwrap();
    let output = chat.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("108.00"));
    let sessions = o.path.join(".echidna/sessions");
    let session = fs::read_dir(&sessions)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .file_name();
    assert!(
        !fs::read_to_string(sessions.join(&session).join("events.jsonl"))
            .unwrap()
            .contains("108.00")
    );
    #[cfg(unix)]
    assert!(
        o.cli()
            .args(["session", "delete", session.to_str().unwrap()])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(o.view()["subjects"], first["subjects"]);
    let other = Office::new();
    fs::create_dir_all(other.db().parent().unwrap()).unwrap();
    fs::copy(o.db(), other.db()).unwrap();
    let refused = other
        .cli()
        .args(["capabilities", "--since", "0"])
        .output()
        .unwrap();
    assert!(!refused.status.success() && refused.stdout.is_empty());
    let error = String::from_utf8(refused.stderr).unwrap();
    assert!(!error.contains("108.00") && !error.contains("A-017") && !error.contains("private"));
    fs::remove_file(o.path.join("invoice.txt")).unwrap();
    let deleted = o.query(&["--since", "0"]);
    assert!(!deleted.to_string().contains("A-017"));
    assert!(!deleted.to_string().contains("108.00"));
    fs::write(o.path.join("invoice.txt"), ORIGINAL).unwrap();
    let restored = o.detail("document:A-017");
    assert_eq!(restored["evidence"], json!([]));
    let db = Connection::open(o.db()).unwrap();
    for table in ["evidence", "subject", "snapshot"] {
        let column = if table == "evidence" {
            "value"
        } else {
            "current_view"
        };
        let count: i64 = db
            .query_row(
                &format!("SELECT count(*) FROM {table} WHERE {column} LIKE '%108.00%'"),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0)
    }
}

#[cfg(unix)]
#[test]
fn project_reset_erases_all_indexes_without_removing_the_original() {
    let mut o = Office::new();
    o.add(field("private", "108.00", -10));
    o.save();
    o.view();
    let reset = o
        .cli()
        .args(["session", "reset", "--confirm-project"])
        .arg(&o.path)
        .output()
        .unwrap();
    assert!(
        reset.status.success(),
        "{}",
        String::from_utf8_lossy(&reset.stderr)
    );
    assert!(!o.db().exists() && !o.source().exists());
    assert_eq!(
        fs::read_to_string(o.path.join("invoice.txt")).unwrap(),
        ORIGINAL
    );
    assert!(!o.query(&["--since", "0"]).to_string().contains("A-017"));
}

#[test]
fn corrections_are_bounded_and_shared_work_is_project_only() {
    let mut o = Office::new();
    let claim = json!({"kind":"sample","activity":"amount","sample_id":"joint","condition":"electronic","document":"A-017",
        "revision":revision(),"rule_version":"v1","schema_valid":true,"correct":true,"basis":"user_confirmation"});
    o.add(event("team", &stamp(-5), claim));
    o.add(field("source", "108.00", -10));
    let mut withdraw = field("withdraw", "", -2);
    withdraw["claim"]["basis"] = "withdrawal".into();
    withdraw["supersedes"] = "source".into();
    o.add(withdraw);
    o.save();
    let view = o.view();
    let activity = &get(&view, "activity:amount")["data"];
    assert_eq!(activity["quality"]["outputs"], 1);
    assert_eq!(activity["models"][0]["quality"]["outputs"], 0);
    assert_eq!(activity["fact"]["state"], "unknown");
    let mut wrong = field("wrong", "500.00", -1);
    wrong["supersedes"] = "source".into();
    wrong["claim"]["field"] = "other".into();
    o.add(wrong);
    o.save();
    let refused = o.cli().arg("capabilities").output().unwrap();
    assert!(!refused.status.success() && refused.stdout.is_empty());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("Correction"));
}

#[test]
fn a11_failed_publication_retains_the_previous_cutoff_and_replays_only_once() {
    let mut o = Office::new();
    o.add(field("prior", "108.00", -60));
    o.save();
    let old = o.view();
    let db = Connection::open(o.db()).unwrap();
    db.execute_batch("CREATE TRIGGER interrupt_snapshot BEFORE INSERT ON subject BEGIN SELECT RAISE(ABORT,'test interruption'); END;").unwrap();
    let mut corrected = field("rechecked", "109.00", -10);
    corrected["supersedes"] = "prior".into();
    o.add(corrected);
    o.save();
    let failed = o.view();
    assert_eq!(failed["generation"], old["generation"]);
    assert_eq!(failed["as_of"], old["as_of"]);
    assert_eq!(failed["stale"], true);
    assert_eq!(failed["current"], "unknown");
    assert!(
        failed["sync_error"]
            .as_str()
            .unwrap()
            .contains("test interruption")
    );
    assert!(failed["last_known"].to_string().contains("108.00"));
    assert!(!failed.to_string().contains("109.00"));
    assert_eq!(
        db.query_row("SELECT count(*) FROM evidence", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    db.execute_batch("DROP TRIGGER interrupt_snapshot").unwrap();
    let replayed = o.detail("document:A-017");
    assert_eq!(replayed["generation"], 2);
    assert_eq!(replayed["evidence"].as_array().unwrap().len(), 2);
    assert_eq!(
        get(&replayed, "document:A-017")["data"]["fields"]["total_cny"]["value"],
        "109.00"
    );
    let why = o.query(&["--subject", "document:A-017", "--since", "1"]);
    assert_eq!(why["changes"][0]["cause"]["event_id"], "rechecked");
    assert_eq!(why["changes"][0]["cause"]["supersedes"], "prior");
}

#[test]
fn stale_failure_never_implies_recovery_and_service_events_do_not_change_configuration() {
    let mut o = Office::new();
    let start = o.view();
    let m = get(&start, "primary");
    let mut limited = event(
        "limit",
        &stamp(-100),
        json!({"kind":"service","model":m["subject_id"],"outcome":"rate_limited"}),
    );
    limited["valid_until"] = stamp(-10).into();
    o.add(limited);
    o.save();
    let expired = o.view();
    assert_eq!(get(&expired, "primary")["state"], "unconfirmed");
    assert_eq!(
        get(&expired, "primary")["data"]["service"]["last"]["outcome"],
        "rate_limited"
    );
    o.add(event(
        "permission",
        &stamp(-3),
        json!({"kind":"permission","model":m["subject_id"],"allowed":false}),
    ));
    o.add(event(
        "reject",
        &stamp(-2),
        json!({"kind":"service","model":m["subject_id"],"outcome":"image_rejected"}),
    ));
    o.save();
    let after = o.view();
    let active = get(&after, "primary");
    assert_eq!(active["state"], "image_rejected");
    assert_eq!(active["data"]["authorization"], false);
    assert_eq!(active["data"]["configured"], m["data"]["configured"]);
    assert_eq!(active["data"]["configured_at"], m["data"]["configured_at"]);
}

#[test]
fn credential_change_hides_the_old_profile_including_derived_history() {
    let mut o = Office::new();
    let initial = o.view();
    let primary = get(&initial, "primary");
    let id = primary["subject_id"].as_str().unwrap();
    let sample = json!({"kind":"sample","activity":"amount","sample_id":"scoped","document":"A-017",
        "revision":revision(),"condition":"electronic","rule_version":"v1","schema_valid":true,
        "basis":"independent_check","correct":true,"attribution":{"model":id,"revision":primary["revision"],
        "config_id":primary["data"]["config_id"]}});
    o.add(event("private-check", &stamp(-10), sample));
    o.add(field("keep", "108.00", -10));
    o.save();
    let before = o.view();
    assert_eq!(
        get(&before, "activity:amount")["data"]["quality"]["outputs"],
        1
    );
    let config = o.path.join("provider.toml");
    let old = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        old.replace("CYBER_AGENT_PRIMARY_API_KEY", "CYBER_AGENT_OTHER_API_KEY"),
    )
    .unwrap();
    for query in [
        &["--since", "0"][..],
        &["--subject", "activity:amount", "--since", "1"][..],
        &[],
    ] {
        let after = o.query(query);
        let text = after.to_string();
        assert!(
            !text.contains(id)
                && !text.contains("private-check")
                && !text.contains("\"outputs\":1")
        );
        assert!(text.contains("108.00"));
    }
    let denied = o
        .cli()
        .args(["capabilities", "--subject", id, "--since", "0"])
        .output()
        .unwrap();
    assert!(!denied.status.success() && denied.stdout.is_empty());
    fs::write(&config, old).unwrap();
    assert_eq!(
        get(&o.view(), "activity:amount")["data"]["quality"]["outputs"],
        1
    );
}

#[test]
fn a_complete_catalog_can_retire_an_alias_without_reusing_its_epoch() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut o = Office::new();
    o.base(&listener);
    let catalog =
        json!({"data":[{"id":"paper","input_modalities":["text","image"]},{"id":"archived"}]});
    o.catalog(&listener, 200, catalog.clone());
    let first = o.view();
    let primary = get(&first, "vision");
    let archived = first["subjects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["display_name"] == "archived")
        .unwrap();
    let sample = json!({"kind":"sample","activity":"amount","sample_id":"previous","document":"A-017",
        "revision":revision(),"condition":"electronic","rule_version":"v1","schema_valid":true,
        "basis":"independent_check","correct":true,"attribution":{"model":archived["subject_id"],
        "revision":archived["revision"],"config_id":"other"}});
    o.add(event("catalog-observation", &stamp(-1), sample));
    o.add(binding(primary, "r1", &stamp(-5)));
    o.save();
    assert_eq!(get(&o.view(), "vision")["revision"], "local/paper@r1");
    assert!(
        o.detail("activity:amount")
            .to_string()
            .contains("catalog-observation")
    );
    o.catalog(&listener, 200, json!({"data":[{"id":"new"}]}));
    let hidden = o.query(&["--subject", "activity:amount", "--since", "0"]);
    assert!(
        !hidden.to_string().contains("catalog-observation")
            && !hidden.to_string().contains("archived")
    );
    let gap = o.view();
    assert!(get(&gap, "vision")["data"]["declared"].is_null());
    o.catalog(&listener, 200, catalog.clone());
    let restored = o.view();
    assert!(get(&restored, "vision")["data"]["identity"].is_null());
    assert_ne!(get(&restored, "vision")["revision"], primary["revision"]);
    o.catalog(&listener, 200, catalog);
    assert_eq!(
        get(&o.view(), "vision")["revision"],
        get(&restored, "vision")["revision"]
    );
}

#[test]
fn conflict_survives_expiry_until_explicit_withdrawal() {
    let mut o = Office::new();
    let mut expired = field("first", "108.00", -60);
    expired["valid_until"] = stamp(-30).into();
    o.add(expired);
    o.save();
    let stale = o.view();
    let total = &get(&stale, "document:A-017")["data"]["fields"]["total_cny"];
    assert!(total["value"].is_null());
    assert_eq!(total["last_known"]["value"], "108.00");
    o.add(field("second", "128.00", -5));
    o.save();
    let both = o.detail("document:A-017");
    let fact = &get(&both, "document:A-017")["data"]["fields"]["total_cny"];
    assert_eq!(fact["state"], "conflict");
    assert_eq!(fact["evidence_refs"], json!(["first", "second"]));
    assert_eq!(both["evidence"][1]["freshness"], "stale");
    let mut withdrawal = field("withdrawn", "", -1);
    withdrawal["claim"]["basis"] = "withdrawal".into();
    withdrawal["supersedes"] = "first".into();
    o.add(withdrawal);
    o.save();
    assert_eq!(
        get(&o.view(), "document:A-017")["data"]["fields"]["total_cny"]["value"],
        "128.00"
    );
}

#[test]
fn expired_binding_starts_a_new_unverified_period_and_future_events_are_rejected() {
    let mut o = Office::new();
    let initial = o.view();
    let model = get(&initial, "primary");
    o.add(event(
        "early",
        &stamp(-300),
        json!({"kind":"sample","sample_id":"previous","activity":"amount",
        "document":"A-017","revision":revision(),"condition":"electronic","rule_version":"v1",
        "basis":"independent_check","correct":true,"attribution":{"model":model["subject_id"],
        "revision":model["revision"],"config_id":model["data"]["config_id"]}}),
    ));
    o.save();
    assert_eq!(
        get(&o.view(), "activity:amount")["data"]["models"][0]["quality"]["outputs"],
        1
    );
    let mut expired = binding(model, "r1", &stamp(-120));
    expired["valid_until"] = stamp(-1).into();
    o.add(expired);
    o.save();
    let view = o.view();
    assert_ne!(get(&view, "primary")["revision"], model["revision"]);
    assert_eq!(
        get(&view, "activity:amount")["data"]["models"][0]["quality"]["outputs"],
        0
    );
    o.add(event(
        "future",
        &stamp(600),
        json!({"kind":"permission","model":model["subject_id"],"allowed":true}),
    ));
    o.save();
    let rejected = o.cli().arg("capabilities").output().unwrap();
    assert!(!rejected.status.success() && rejected.stdout.is_empty());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("future"));
    o.feed["evidence"].as_array_mut().unwrap().pop();
    o.save();
    assert_eq!(o.view()["generation"], view["generation"]);
}
