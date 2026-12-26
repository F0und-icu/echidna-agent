//! Supplemental process facts are attached to an exact typed Session source.
//! A failed append can only refer to the original Call, never to a Receipt.
use super::*;
use crate::domain::events::OccurredAt;
use crate::domain::tools::{CommandFact, ToolCallId};

pub(crate) struct Observation {
    pub call_id: String,
    pub observed_at: String,
    pub plan_fingerprint: String,
    pub facts: Option<Vec<(Option<u8>, CommandFact)>>,
}

pub(crate) fn record(
    project: &Project,
    session: &str,
    source_id: &str,
    call_id: &ToolCallId,
    at: &OccurredAt,
    plan_fingerprint: &str,
    facts: Option<&[(Option<u8>, CommandFact)]>,
) -> Result<()> {
    let facts = facts.map(serde_json::to_string).transpose()?;
    let db = open(project, Some(std::time::Duration::from_millis(250)))?;
    db.execute(
        "INSERT INTO command_observation VALUES(?1,?2,?3,?4,?5,?6)",
        params![
            session,
            source_id,
            call_id.as_str(),
            at.as_str(),
            plan_fingerprint,
            facts
        ],
    )?;
    Ok(())
}

pub(crate) fn read(project: &Project, session: &str) -> Result<BTreeMap<String, Observation>> {
    let mut entries = BTreeMap::new();
    let control = project.control_directory();
    check_owner(&control, true)?;
    let dir = control.join("capabilities");
    let path = dir.join("index.sqlite3");
    // Older projects and indexes remain readable without creating or
    // migrating anything when the operator inspects a past command.
    if !dir.try_exists()? {
        return Ok(entries);
    }
    check_owner(&dir, true)?;
    if !path.try_exists()? {
        return Ok(entries);
    }
    check_owner(&path, false)?;
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    check_scope(&db, project.project_id().as_str())?;
    if !db.table_exists(None, "command_observation")? {
        return Ok(entries);
    }
    let mut statement = db.prepare(
        "SELECT call_id,source_id,observed_at,plan_fingerprint,facts FROM command_observation WHERE session_id=?1"
    )?;
    let mut rows = statement.query([session])?;
    while let Some(row) = rows.next()? {
        let facts = row
            .get::<_, Option<String>>(4)?
            .map(|raw| serde_json::from_str(&raw))
            .transpose()?;
        entries.insert(
            row.get(1)?,
            Observation {
                call_id: row.get(0)?,
                observed_at: row.get(2)?,
                plan_fingerprint: row.get(3)?,
                facts,
            },
        );
    }
    Ok(entries)
}
