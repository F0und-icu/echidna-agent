//! Read only the canonical audit/usage projection. Legacy audits have no
//! endpoint/credential identity, so are never assigned to today's channel.
use super::*;
use crate::adapters::file_revision::FileRevision;
use crate::adapters::project_event_store::{
    SessionStreamCheckpoint, visit_existing_session_records, visit_session_records_after_checkpoint,
};
use crate::domain::events::EventEnvelope;
use crate::domain::session::SessionEvent;

pub(crate) fn timestamp(raw: &str) -> Result<String> {
    // The durable CLI format stores whole nanoseconds, without zero padding.
    if let Some((s, n)) = raw.strip_prefix("unix:").and_then(|v| v.split_once('.')) {
        let invalid = || Error::Invalid("Malformed audit time".into());
        let secs = s.parse::<i64>().map_err(|_| invalid())?;
        let nanos = n.parse::<u32>().map_err(|_| invalid())?;
        let t = time::OffsetDateTime::from_unix_timestamp(secs)
            .and_then(|t| t.replace_nanosecond(nanos))
            .map_err(|_| invalid())?;
        return Ok(Moment(t).into());
    }
    Moment::try_from(raw.to_owned())
        .map(String::from)
        .map_err(|e| Error::Invalid(e.to_string()))
}

fn observe(
    db: &Connection,
    project: &Project,
    session: &str,
    event: &EventEnvelope<Value>,
) -> Result<()> {
    if !matches!(
        event.event_type.as_str(),
        "session.request_audit_recorded"
            | "model.usage_recorded"
            | "session.task_selection_usage_recorded"
    ) {
        return Ok(());
    }
    let entry = SessionEvent::decode(&event.event_type, &event.payload)
        .map_err(|e| Error::Invalid(e.to_string()))?;
    match entry {
        SessionEvent::RequestAuditRecorded { manifest } => {
            if manifest.binding().project_id() != project.project_id()
                || manifest.binding().session_stream_id() != &event.stream_id
                || manifest.audit_event_id() != &event.event_id
            {
                return Err(Error::Invalid("Mismatched audit binding".into()));
            }
            db.execute("INSERT INTO audit(event_id,session_id,provider,alias,occurred_at) VALUES(?1,?2,?3,?4,?5)",
                params![event.event_id.as_str(),session,manifest.model().provider_id,manifest.model().model_id.to_string(),
                    timestamp(event.occurred_at.as_str())?])?;
        }
        SessionEvent::ModelUsageRecorded {
            request_audit_event_id,
            usage,
            ..
        }
        | SessionEvent::TaskSelectionUsageRecorded {
            request_audit_event_id,
            usage,
            ..
        } => {
            if db.execute("UPDATE audit SET input_tokens=?1,output_tokens=?2 WHERE session_id=?3 AND event_id=?4",
                params![i64::try_from(usage.input_tokens).map_err(|e|Error::Invalid(e.to_string()))?,i64::try_from(usage.output_tokens).map_err(|e|Error::Invalid(e.to_string()))?,session,request_audit_event_id.as_str()])?!=1 {
                return Err(Error::Invalid("Usage has no matching request audit".into()));
            }
        }
        _ => unreachable!(),
    }
    Ok(())
}

pub(super) fn sync(
    db: &Connection,
    project: &Project,
    channels: &[Channel],
    at: Moment,
) -> Result<Value> {
    let mut pending = db.prepare("SELECT session_id,receipt FROM pending_attempt")?;
    let mut rows = pending.query([])?;
    while let Some(row) = rows.next()? {
        let receipt: Receipt = serde_json::from_str(&row.get::<_, String>(1)?)?;
        insert(db, &receipt, Some(&row.get::<_, String>(0)?), at)?;
    }
    db.execute("DELETE FROM pending_attempt", [])?;
    let sessions = project.existing_session_ids()?;
    let names: BTreeSet<_> = sessions.iter().map(|id| id.as_str()).collect();
    let indexed=db.prepare("SELECT session_id FROM audit_cursor UNION SELECT session_id FROM evidence WHERE session_id IS NOT NULL UNION SELECT session_id FROM command_observation")?
        .query_map([], |row|row.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    for id in indexed {
        if !names.contains(id.as_str()) {
            purge_session(db, &id)?;
        }
    }
    for id in sessions {
        let path = project.session_stream_path_existing(&id)?;
        let revision = serde_json::to_string(&FileRevision::of(&fs::metadata(&path)?)?)?;
        let old = db
            .query_row(
                "SELECT revision,checkpoint FROM audit_cursor WHERE session_id=?1",
                [id.as_str()],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        if old.as_ref().is_some_and(|(r, _)| r == &revision) {
            continue;
        }
        let previous = old
            .map(|(_, c)| serde_json::from_str::<SessionStreamCheckpoint>(&c))
            .transpose()?;
        let mut last_sequence = previous.as_ref().and_then(|p| p.last_sequence);
        let mut read =
            |event: &EventEnvelope<Value>, _: usize, _: usize, _: blake3::Hash, _: &[u8]| {
                last_sequence = Some(event.sequence);
                observe(db, project, id.as_str(), event).map_err(|e| ProjectEventStoreError::Io {
                    operation: "project capability audit",
                    path: path.clone(),
                    source: io::Error::other(e),
                })
            };
        let (bytes, hash) = match previous {
            Some(checkpoint) => {
                visit_session_records_after_checkpoint(project, &id, &checkpoint, &mut read)?
            }
            None => visit_existing_session_records(project, &id, &mut read)?,
        };
        let cursor = SessionStreamCheckpoint {
            bytes,
            hash: *hash.as_bytes(),
            last_sequence,
        };
        db.execute(
            "INSERT OR REPLACE INTO audit_cursor VALUES(?1,?2,?3)",
            params![id.as_str(), revision, serde_json::to_string(&cursor)?],
        )?;
    }
    let mut stmt=db.prepare("SELECT provider,alias,count(*),count(input_tokens),sum(input_tokens),sum(output_tokens),
        max(occurred_at) FROM audit a WHERE NOT EXISTS(SELECT 1 FROM evidence e WHERE e.event_id=a.event_id)
        GROUP BY provider,alias ORDER BY provider,alias")?;
    let mut rows=stmt.query_map([], |r|Ok(json!({"provider":r.get::<_,String>(0)?,"alias":r.get::<_,String>(1)?,
        "attempts":r.get::<_,i64>(2)?,"with_usage":r.get::<_,i64>(3)?,"input_tokens":r.get::<_,Option<i64>>(4)?,
        "output_tokens":r.get::<_,Option<i64>>(5)?,"last_attempt":r.get::<_,String>(6)?})))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.retain(|row| {
        channels
            .iter()
            .any(|c| row["provider"] == c.provider && row["alias"] == c.alias)
    });
    Ok(Value::Array(rows))
}
