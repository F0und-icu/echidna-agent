//! A private, rebuildable read model. No chat or request body is persisted here.
mod audit;
mod catalog;
pub(crate) mod commands;
mod feed;
mod history;
mod snapshot;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::project_event_store::{Project, ProjectEventStoreError};
use crate::domain::capabilities::{self, Channel, Claim, Gap, Moment, Receipt, Subject};
use crate::model_catalog::CatalogModel;

pub(crate) use audit::timestamp;
pub(crate) use catalog::observe_catalog;
pub(crate) use snapshot::query;

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("Capability index belongs to a different scope or is inaccessible")]
    Access,
    #[error("Capability source: {0}")]
    Invalid(String),
    #[error("Capability index: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("Capability data: {0}")]
    Data(#[from] serde_json::Error),
    #[error("Capability file: {0}")]
    File(#[from] io::Error),
    #[error(transparent)]
    Project(#[from] ProjectEventStoreError),
}

type Result<T> = std::result::Result<T, Error>;

fn check_owner(path: &Path, directory: bool) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if (directory && !metadata.is_dir()) || (!directory && !metadata.is_file()) {
        return Err(Error::Access);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // Project history is private to its owning OS user. A writable shared
        // parent or a linked database would defeat that boundary.
        if metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o022 != 0
            || (!directory && metadata.nlink() != 1)
        {
            return Err(Error::Access);
        }
    }
    Ok(())
}

fn directory(project: &Project) -> Result<PathBuf> {
    let control = project.control_directory();
    check_owner(&control, true)?;
    let path = control.join("capabilities");
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    if let Err(e) = builder.create(&path)
        && e.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(e.into());
    }
    check_owner(&path, true)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = fs::metadata(&path)?.permissions();
        if permissions.mode() & 0o077 != 0 {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(path)
}

fn open(project: &Project, busy_timeout: Option<std::time::Duration>) -> Result<Connection> {
    let path = directory(project)?.join("index.sqlite3");
    if path.try_exists()? {
        check_owner(&path, false)?
    }
    let db =
        Connection::open_with_flags(path, OpenFlags::default() | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
    if let Some(timeout) = busy_timeout {
        db.busy_timeout(timeout)?;
    }
    db.execute_batch(include_str!("schema.sql"))?;
    let scope = project.project_id().as_str();
    db.execute("INSERT OR IGNORE INTO scope VALUES(1,?1,1)", [scope])?;
    check_scope(&db, scope)?;
    Ok(db)
}

fn check_scope(db: &Connection, scope: &str) -> Result<()> {
    if !db.query_row(
        "SELECT scope_id=?1 AND schema_version=1 FROM scope",
        [scope],
        |r| r.get::<_, bool>(0),
    )? {
        return Err(Error::Access);
    }
    Ok(())
}

fn now() -> Moment {
    Moment(time::OffsetDateTime::now_utc())
}

fn insert(
    db: &Connection,
    receipt: &Receipt,
    session: Option<&str>,
    recorded: Moment,
) -> Result<()> {
    let mut dependencies = Vec::new();
    let mut rule = None;
    let mut sample = None;
    let (subject, revision, kind) = match &receipt.claim {
        Claim::Field {
            document,
            revision,
            field,
            ..
        } => (
            format!("document:{document}"),
            revision.as_str(),
            format!("field:{field}"),
        ),
        Claim::Sample {
            activity,
            document,
            revision,
            sample_id,
            rule_version,
            attribution,
            ..
        } => {
            dependencies.push(format!("document:{document}@{revision}"));
            if let Some(a) = attribution {
                dependencies.push(format!("{}@{}", a.model, a.revision));
            }
            dependencies.push(format!("activity:{activity}@{rule_version}"));
            rule = Some(rule_version);
            sample = Some(sample_id);
            (
                format!("activity:{activity}"),
                revision.as_str(),
                "sample".to_owned(),
            )
        }
        Claim::Binding { model, identity } => {
            (model.clone(), identity.version.as_str(), "binding".into())
        }
        Claim::Permission { model, .. } => (model.clone(), "channel", "permission".into()),
        Claim::Service { model, .. } => (model.clone(), "channel", "service".into()),
        Claim::Public {
            identity, metric, ..
        } => (
            format!("public:{}/{}", identity.vendor, identity.canonical_id),
            identity.version.as_str(),
            metric.clone(),
        ),
    };
    let source = if session.is_some() {
        "request_audit"
    } else {
        "verification_feed"
    };
    db.execute("INSERT INTO evidence(scope_id,event_id,source_kind,source_event_id,subject_id,revision,claim,sample_id,
        source_ref,observed_at,recorded_at,valid_until,supersedes,rule_version,session_id,value)
        SELECT scope_id,?1,?2,?1,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14 FROM scope",
        params![receipt.event_id,source,subject,revision,kind,sample,receipt.source_ref,
            String::from(receipt.observed_at),String::from(recorded),receipt.expires().map(String::from),
            receipt.supersedes,rule,session,serde_json::to_string(&receipt.claim)?])?;
    for dependency in dependencies {
        db.execute(
            "INSERT INTO dependency_refs VALUES(?1,?2)",
            params![dependency, receipt.event_id],
        )?;
    }
    Ok(())
}

pub(crate) fn observe_attempt(project: &Project, session: &str, receipt: &Receipt) -> Result<()> {
    // A concurrent cold read can hold SQLite's writer lock. The canonical
    // audit is durable already, so never wait on that scan in the model path.
    let mut db = open(project, Some(std::time::Duration::ZERO))?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT INTO pending_attempt VALUES(?1,?2,?3) ON CONFLICT(event_id) DO NOTHING",
        params![receipt.event_id, session, serde_json::to_string(receipt)?],
    )?;
    tx.execute("DELETE FROM read_state", [])?;
    tx.commit()?;
    Ok(())
}

// Historical activity rows include both a breakdown and the project total.
// Dropping just the model profile would still expose its counts via --since.
fn forget_subject(db: &Connection, id: &str) -> Result<()> {
    if id.starts_with("model:") {
        db.execute(
            "DELETE FROM subject WHERE kind='activity' AND
             (EXISTS (SELECT 1 FROM json_each(current_view,'$.data.models') m
                      WHERE json_extract(m.value,'$.attribution.model')=?1)
              OR EXISTS (SELECT 1 FROM json_each(current_view,'$.data.other_cohorts') c
                         WHERE json_extract(c.value,'$.attribution.model')=?1))",
            [id],
        )?;
    } else if let Some(document) = id.strip_prefix("document:") {
        db.execute(
            "DELETE FROM subject WHERE kind='activity'
             AND json_extract(current_view,'$.data.definition.document')=?1",
            [document],
        )?;
    }
    db.execute("DELETE FROM subject WHERE subject_id=?1", [id])?;
    Ok(())
}

fn purge_session(db: &Connection, session: &str) -> Result<()> {
    db.execute(
        "DELETE FROM command_observation WHERE session_id=?1",
        [session],
    )?;
    db.execute("DELETE FROM read_state", [])?;
    db.execute("DELETE FROM pending_attempt WHERE session_id=?1", [session])?;
    let models = db
        .prepare("SELECT DISTINCT subject_id FROM evidence WHERE session_id=?1")?
        .query_map([session], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<BTreeSet<_>>>()?;
    db.execute("UPDATE subject SET cause=NULL,reason='source_removed' WHERE json_extract(cause,'$.event_id')
        IN (SELECT event_id FROM evidence WHERE session_id=?1)",[session])?;
    db.execute("DELETE FROM evidence WHERE session_id=?1", [session])?;
    if !models.is_empty() {
        snapshot::remove_attempts(db, &models)?;
    }
    db.execute("DELETE FROM audit_cursor WHERE session_id=?1", [session])?;
    db.execute("DELETE FROM audit WHERE session_id=?1", [session])?;
    Ok(())
}

#[cfg(unix)]
pub(crate) fn forget_session(project: &Project, session: &str) -> Result<()> {
    if !project
        .control_directory()
        .join("capabilities")
        .try_exists()?
    {
        return Ok(());
    }
    let mut db = open(project, None)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    purge_session(&tx, session)?;
    tx.commit()?;
    Ok(())
}
