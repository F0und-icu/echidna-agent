//! Optional, complete local verifier export. Missing sources revoke the
//! corresponding private projection, including history and reverse links.
use super::*;
use crate::adapters::file_revision::FileRevision;
use crate::domain::capabilities::{Activity, Basis, Document, Sources};
use sha2::{Digest, Sha256};
use std::path::Component;

pub(super) struct Feed {
    pub documents: Vec<(Document, String)>,
    pub activities: Vec<Activity>,
    pub evidence: Vec<Receipt>,
    pub missing_documents: bool,
}

fn identifier(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
}

fn digest(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn original(project: &Project, path: &str) -> Result<Option<(fs::File, String)>> {
    let relative = Path::new(path);
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
        || [".echidna", ".cyber-agent", ".git"]
            .iter()
            .any(|d| relative.starts_with(d))
    {
        return Err(Error::Invalid(
            "Use a project-relative document path outside control directories".into(),
        ));
    }
    let path = project.root().join(relative);
    let file = match fs::canonicalize(&path).and_then(|canonical| {
        if canonical != path {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        fs::File::open(&path)
    }) {
        Ok(file) => file,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e.into()),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(Error::Invalid("Expected a regular document".into()));
    }
    let key = serde_json::to_string(&FileRevision::of(&meta)?)?;
    Ok(Some((file, key)))
}

pub(super) fn unchanged(db: &Connection, project: &Project) -> Result<bool> {
    let mut stmt = db.prepare("SELECT path,file_revision FROM document_cursor")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let Some((_, key)) = original(project, &row.get::<_, String>(0)?)? else {
            return Ok(false);
        };
        if key != row.get::<_, String>(1)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn document_revision(db: &Connection, project: &Project, doc: &Document) -> Result<Option<String>> {
    let Some((file, key)) = original(project, &doc.path)? else {
        return Ok(None);
    };
    let cached = db
        .query_row(
            "SELECT content_revision FROM document_cursor WHERE id=?1 AND file_revision=?2 AND path=?3",
            params![doc.id, key,doc.path],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    if cached.is_some() {
        return Ok(cached);
    }
    let mut hash = Sha256::new();
    use io::Read;
    let mut buf = [0; 16384];
    loop {
        let count = (&file).read(&mut buf)?;
        if count == 0 {
            break;
        }
        hash.update(&buf[..count]);
    }
    let revision = format!("{:x}", hash.finalize());
    db.execute(
        "INSERT OR REPLACE INTO document_cursor VALUES(?1,?2,?3,?4)",
        params![doc.id, doc.path, key, revision],
    )?;
    Ok(Some(revision))
}

fn same_target(left: &Claim, right: &Claim) -> bool {
    match (left, right) {
        (
            Claim::Field {
                document: a,
                revision: b,
                field: c,
                location: d,
                ..
            },
            Claim::Field {
                document: w,
                revision: x,
                field: y,
                location: z,
                ..
            },
        ) => (a, b, c, d) == (w, x, y, z),
        (
            Claim::Sample {
                activity: a,
                document: b,
                revision: c,
                sample_id: d,
                attribution: e,
                condition: f,
                rule_version: g,
                ..
            },
            Claim::Sample {
                activity: t,
                document: u,
                revision: v,
                sample_id: w,
                attribution: x,
                condition: y,
                rule_version: z,
                ..
            },
        ) => (a, b, c, d, e, f, g) == (t, u, v, w, x, y, z),
        (Claim::Binding { model: a, .. }, Claim::Binding { model: b, .. })
        | (Claim::Permission { model: a, .. }, Claim::Permission { model: b, .. }) => a == b,
        _ => false,
    }
}

fn visible(
    receipt: &Receipt,
    docs: &BTreeSet<String>,
    activities: &BTreeSet<String>,
) -> Result<bool> {
    let valid_text = |value: &str| {
        !value.trim().is_empty() && value.len() <= 1024 && !value.chars().any(char::is_control)
    };
    if !identifier(&receipt.event_id)
        || !valid_text(&receipt.source_ref)
        || receipt
            .valid_until
            .is_some_and(|end| end <= receipt.observed_at)
    {
        return Err(Error::Invalid(
            "Invalid evidence identifier, location or validity interval".into(),
        ));
    }
    let present = match &receipt.claim {
        Claim::Field {
            document,
            revision,
            field,
            location,
            value,
            basis,
        } => {
            if !digest(revision)
                || !valid_text(field)
                || !valid_text(location)
                || (*basis != Basis::Withdrawal && !valid_text(value))
            {
                return Err(Error::Invalid("Invalid field check".into()));
            }
            docs.contains(document)
        }
        Claim::Sample {
            activity,
            document,
            revision,
            condition,
            rule_version,
            sample_id,
            basis,
            correct,
            attribution,
            ..
        } => {
            if !digest(revision)
                || !identifier(sample_id)
                || !valid_text(condition)
                || !valid_text(rule_version)
                || (*basis == Basis::ModelOutput && correct.is_some())
                || attribution.as_ref().is_some_and(|a| {
                    !valid_text(&a.model) || !valid_text(&a.config_id) || !valid_text(&a.revision)
                })
            {
                return Err(Error::Invalid(
                    "Invalid sample or unverified accuracy claim".into(),
                ));
            }
            docs.contains(document) && activities.contains(activity)
        }
        Claim::Binding { identity, .. } | Claim::Public { identity, .. } => {
            if !identifier(&identity.vendor)
                || !valid_text(&identity.canonical_id)
                || identity.canonical_id.contains('@')
                || !identifier(&identity.version)
            {
                return Err(Error::Invalid("Invalid model identity".into()));
            }
            true
        }
        _ => true,
    };
    Ok(present)
}

pub(super) fn withdrawn(e: &Receipt) -> bool {
    matches!(
        e.claim,
        Claim::Field {
            basis: Basis::Withdrawal,
            ..
        } | Claim::Sample {
            basis: Basis::Withdrawal,
            ..
        }
    )
}

pub(super) fn source(project: &Project) -> Result<Option<fs::File>> {
    let path = project
        .control_directory()
        .join("capabilities/sources.json");
    if !path.try_exists()? {
        return Ok(None);
    }
    check_owner(&path, false)?;
    Ok(Some(fs::File::open(path)?))
}

pub(super) fn load(db: &Connection, project: &Project, file: Option<fs::File>) -> Result<Feed> {
    let mut feed = Feed {
        documents: Vec::new(),
        activities: Vec::new(),
        evidence: Vec::new(),
        missing_documents: false,
    };
    let Some(file) = file else {
        return Ok(feed);
    };
    let sources: Sources = serde_json::from_reader(io::BufReader::new(file))?;
    if sources.scope_id != project.project_id().as_str() {
        return Err(Error::Access);
    }
    if sources.schema_version != 1 {
        return Err(Error::Invalid("Unsupported sources schema".into()));
    }
    let mut docs = BTreeSet::new();
    for doc in sources.documents {
        if !identifier(&doc.id) || !docs.insert(doc.id.clone()) || doc.name.trim().is_empty() {
            return Err(Error::Invalid("Invalid or duplicate document".into()));
        }
        if let Some(revision) = document_revision(db, project, &doc)? {
            feed.documents.push((doc, revision));
        } else {
            docs.remove(&doc.id);
            feed.missing_documents = true;
        }
    }
    let mut activities = BTreeSet::new();
    for a in sources.activities {
        if !docs.contains(&a.document) {
            continue;
        }
        if !identifier(&a.id)
            || !activities.insert(a.id.clone())
            || [
                &a.name,
                &a.field,
                &a.condition,
                &a.output,
                &a.acceptance,
                &a.rule_version,
                &a.modality,
            ]
            .iter()
            .any(|v| v.trim().is_empty())
        {
            return Err(Error::Invalid(
                "An activity requires a unique ID, input, output and acceptance criteria".into(),
            ));
        }
        feed.activities.push(a);
    }
    let mut ids = BTreeMap::new();
    for receipt in sources.evidence {
        if !visible(&receipt, &docs, &activities)? {
            continue;
        }
        if let Some(prior) = ids.insert(receipt.event_id.clone(), receipt.clone())
            && prior != receipt
        {
            return Err(Error::Invalid(
                "An evidence ID was reused for a different observation".into(),
            ));
        }
    }
    let mut samples = BTreeMap::new();
    for e in ids.values() {
        if let Some(old_id) = &e.supersedes {
            let Some(old) = ids.get(old_id) else {
                return Err(Error::Invalid("Missing correction target".into()));
            };
            if !same_target(&old.claim, &e.claim)
                || old.observed_at >= e.observed_at
                || matches!(
                    e.claim,
                    Claim::Field {
                        basis: Basis::ModelOutput,
                        ..
                    } | Claim::Sample {
                        basis: Basis::ModelOutput,
                        ..
                    }
                )
            {
                return Err(Error::Invalid(
                    "Correction must address the same earlier claim".into(),
                ));
            }
        } else if withdrawn(e) {
            return Err(Error::Invalid("Withdrawal requires a target".into()));
        }
        if let Claim::Sample {
            activity,
            sample_id,
            ..
        } = &e.claim
            && let Some(old) = samples.insert((activity, sample_id), &e.claim)
            && !same_target(old, &e.claim)
        {
            return Err(Error::Invalid(
                "A delivery cannot belong to different cohorts".into(),
            ));
        }
    }
    feed.evidence = ids.into_values().collect();
    Ok(feed)
}

pub(super) fn sync(db: &Connection, feed: &Feed, at: Moment) -> Result<()> {
    let mut stmt = db.prepare(
        "SELECT event_id,value,observed_at,source_ref,supersedes,valid_until
         FROM evidence WHERE source_kind='verification_feed'",
    )?;
    let mut previous = stmt
        .query_map([], |r| {
            let stored = (
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
            );
            Ok((r.get::<_, String>(0)?, stored))
        })?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
    for e in &feed.evidence {
        if e.observed_at > at {
            return Err(Error::Invalid(
                "Evidence cannot be observed in the future".into(),
            ));
        }
        if let Some(old) = previous.remove(&e.event_id) {
            if old
                != (
                    serde_json::to_string(&e.claim)?,
                    String::from(e.observed_at),
                    e.source_ref.clone(),
                    e.supersedes.clone(),
                    e.expires().map(String::from),
                )
            {
                return Err(Error::Invalid(
                    "Existing evidence is immutable; append a correction".into(),
                ));
            }
        } else {
            let digest = blake3::hash(e.event_id.as_bytes());
            if db.query_row(
                "SELECT EXISTS(SELECT 1 FROM removed_source WHERE digest=?1)",
                [digest.as_bytes()],
                |row| row.get::<_, bool>(0),
            )? {
                continue;
            }
            insert(db, e, None, at)?;
        }
    }
    for id in previous.keys() {
        let digest = blake3::hash(id.as_bytes());
        db.execute(
            "INSERT OR IGNORE INTO removed_source VALUES(?1)",
            [digest.as_bytes()],
        )?;
        let subject: String = db.query_row(
            "SELECT subject_id FROM evidence WHERE event_id=?1",
            [id],
            |row| row.get(0),
        )?;
        if subject.starts_with("public:") {
            db.execute(
                "DELETE FROM subject WHERE kind='model' AND EXISTS
                 (SELECT 1 FROM json_each(current_view,'$.data.public') p WHERE json_extract(p.value,'$.event_id')=?1)",
                [id],
            )?;
        } else {
            forget_subject(db, &subject)?;
        }
        db.execute("DELETE FROM evidence WHERE event_id=?1", [id])?;
    }
    let docs: BTreeSet<_> = feed
        .documents
        .iter()
        .map(|(doc, _)| doc.id.as_str())
        .collect();
    let old = db
        .prepare("SELECT id FROM document_cursor")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in old {
        if !docs.contains(id.as_str()) {
            db.execute("DELETE FROM document_cursor WHERE id=?1", [&id])?;
            forget_subject(db, &format!("document:{id}"))?;
        }
    }
    Ok(())
}
