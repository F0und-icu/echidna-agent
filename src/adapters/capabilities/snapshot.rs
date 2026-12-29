//! Materialize once for CLI and Web, compare only visible subjects. History
//! stores changed rows; unrelated subjects are not copied into every revision.
use super::history::{changes, reason};
use super::*;

struct Record {
    receipt: Receipt,
    recorded_at: Moment,
    source: String,
    dependencies: Vec<String>,
}

fn records(db: &Connection, visible: &BTreeSet<String>) -> Result<Vec<Record>> {
    let mut dependencies = BTreeMap::<String, Vec<String>>::new();
    let mut edges =
        db.prepare("SELECT event_id,dependency FROM dependency_refs ORDER BY dependency")?;
    let mut rows = edges.query([])?;
    while let Some(row) = rows.next()? {
        dependencies
            .entry(row.get(0)?)
            .or_default()
            .push(row.get(1)?);
    }
    let mut stmt=db.prepare("SELECT event_id,source_ref,observed_at,valid_until,supersedes,value,recorded_at,source_kind FROM evidence")?;
    let mut rows = stmt.query([])?;
    let mut records = Vec::new();
    let parse = |s: String| Moment::try_from(s).map_err(|e| Error::Invalid(e.to_string()));
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        records.push(Record {
            dependencies: dependencies.remove(&id).unwrap_or_default(),
            receipt: Receipt {
                event_id: id,
                source_ref: row.get(1)?,
                observed_at: parse(row.get(2)?)?,
                valid_until: row.get::<_, Option<String>>(3)?.map(parse).transpose()?,
                supersedes: row.get(4)?,
                claim: serde_json::from_str(&row.get::<_, String>(5)?)?,
            },
            recorded_at: parse(row.get(6)?)?,
            source: row.get(7)?,
        });
    }
    records.retain(|r| match &r.receipt.claim {
        Claim::Service { model, .. }
        | Claim::Binding { model, .. }
        | Claim::Permission { model, .. } => visible.contains(model),
        Claim::Sample {
            attribution: Some(a),
            ..
        } => visible.contains(&a.model),
        _ => true,
    });
    records.sort_by(|a, b| a.receipt.order().cmp(&b.receipt.order()));
    Ok(records)
}

fn relevant(e: &Receipt, s: &Subject) -> bool {
    match &e.claim {
        Claim::Service { model, .. }
        | Claim::Permission { model, .. }
        | Claim::Binding { model, .. } => s.subject_id == *model,
        Claim::Field {
            document, field, ..
        } => {
            s.subject_id == format!("document:{document}")
                || (s.kind == "activity"
                    && s.data["definition"]["document"] == *document
                    && s.data["definition"]["field"] == *field)
        }
        Claim::Sample { activity, .. } => s.subject_id == format!("activity:{activity}"),
        Claim::Public { identity, .. } => {
            s.kind == "model" && s.data["identity"] == json!(identity)
        }
    }
}

fn details(
    records: &[Record],
    retired: &BTreeSet<&str>,
    subject: &Subject,
    at: Moment,
) -> Vec<Value> {
    records.iter().rev().filter(|r| relevant(&r.receipt,subject)).map(|r|{
        let e=&r.receipt;
        let replaced = match &e.claim {
            Claim::Permission{..} => subject.data["authorization_event"] != e.event_id,
            Claim::Binding{..} => subject.data["binding_event"] != e.event_id,
            _ => retired.contains(e.event_id.as_str())
        };
        let freshness=if replaced {
            "superseded"
        } else if feed::withdrawn(e) {
            "withdrawn"
        } else if e.stale(at) {
            "stale"
        } else if matches!(&e.claim, Claim::Field{revision,..} if
            (subject.kind=="document" && revision!=&subject.revision) ||
            (subject.kind=="activity" && subject.data["document_revision"]!=*revision)) {
            "revision_changed"
        } else {
            "current"
        };
        json!({"event_id":e.event_id,"source_ref":e.source_ref,"source_kind":r.source,
            "observed_at":e.observed_at,"recorded_at":r.recorded_at,"valid_until":e.expires(),
            "supersedes":e.supersedes,"freshness":freshness,"claim":e.claim,"dependency_refs":r.dependencies})
    }).collect()
}

fn project_views(
    directory: &catalog::Directory<'_>,
    feed: &feed::Feed,
    active: &[&Receipt],
    retired: &BTreeSet<&str>,
    at: Moment,
) -> Vec<Subject> {
    let mut views = catalog::profiles(directory, active, at);
    let n = views.len();
    for (doc, revision) in &feed.documents {
        let mut expected = BTreeSet::new();
        let mut checks = Vec::new();
        for &e in active {
            if let Claim::Field {
                document, field, ..
            } = &e.claim
                && document == &doc.id
            {
                expected.insert(field.as_str());
                checks.push(e);
            }
        }
        let activities: Vec<_> = feed
            .activities
            .iter()
            .filter(|a| a.document == doc.id)
            .collect();
        expected.extend(activities.iter().map(|a| a.field.as_str()));
        let (fields, unknown) = capabilities::field_facts(revision, &checks, expected, at);
        let state = if unknown.iter().any(|g| g.reason == "conflict") {
            "conflict"
        } else if fields.is_empty() {
            "registered"
        } else if unknown.is_empty() {
            "confirmed"
        } else {
            "unverified"
        };
        let document = Subject {
            subject_id: format!("document:{}", doc.id),
            kind: "document".into(),
            display_name: doc.name.clone(),
            revision: revision.clone(),
            state: state.into(),
            data: json!({"fields":fields,"readable":true}),
            unknown,
        };
        for activity in activities {
            let evidence: Vec<_> = active
                .iter()
                .copied()
                .filter(|r| matches!(&r.claim,Claim::Sample{activity:id,..} if id==&activity.id))
                .collect();
            views.push(capabilities::assess(
                activity,
                &document,
                &views[..n],
                &evidence,
                retired,
                at,
            ));
        }
        views.push(document);
    }
    views
}

// Session deletion only revokes that Session's attempts. Recalculate the
// service fields at each original cutoff, keeping unrelated corrections,
// configuration timestamps and any other Session's observations.
pub(super) fn remove_attempts(db: &Connection, models: &BTreeSet<String>) -> Result<()> {
    let remaining = records(db, models)?;
    let mut select = db.prepare(
        "SELECT s.subject_id,s.generation,g.as_of,s.current_view
         FROM subject s JOIN snapshot g USING(generation)
         WHERE s.kind IN ('model','activity')",
    )?;
    let mut rows = select.query([])?;
    let mut update =
        db.prepare("UPDATE subject SET current_view=?3 WHERE subject_id=?1 AND generation=?2")?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let at = Moment::try_from(row.get::<_, String>(2)?)
            .map_err(|e| Error::Invalid(e.to_string()))?;
        let service_at = |model: &str| {
            let visible: Vec<_> = remaining
                .iter()
                .filter(|r| {
                    r.recorded_at <= at
                        && matches!(&r.receipt.claim,Claim::Service{model:id,..} if id == model)
                })
                .map(|r| &r.receipt)
                .collect();
            capabilities::service(&visible, at)
        };
        let value: String = row.get(3)?;
        let mut view: Subject = serde_json::from_str(&value)?;
        if models.contains(&id) {
            let (service, mut gaps) = service_at(&id);
            view.state = service["current"].as_str().unwrap().to_owned();
            view.data["service"] = service;
            gaps.extend(
                view.unknown
                    .into_iter()
                    .filter(|g| g.field != "recent_success"),
            );
            view.unknown = gaps;
        } else if view.kind == "activity" {
            for profile in view.data["models"].as_array_mut().unwrap() {
                let model = profile["attribution"]["model"].as_str().unwrap();
                if models.contains(model) {
                    let (service, gaps) = service_at(model);
                    profile["service"] = service["current"].clone();
                    let unknown = profile["unknown"].as_array_mut().unwrap();
                    unknown.retain(|g| g["field"] != "recent_success");
                    let pos = unknown
                        .iter()
                        .position(|g| g["field"] == "authorization")
                        .unwrap_or(unknown.len());
                    unknown.splice(pos..pos, gaps.into_iter().map(|g| json!(g)));
                }
            }
        } else {
            continue;
        }
        let repaired = serde_json::to_string(&view)?;
        if repaired != value {
            update.execute(params![id, row.get::<_, i64>(1)?, repaired])?;
        }
    }
    Ok(())
}

fn previous(db: &Connection) -> Result<BTreeMap<String, Subject>> {
    let mut stmt = db.prepare("SELECT current_view FROM subject WHERE active=1")?;
    let mut rows = stmt.query([])?;
    let mut previous = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let s: Subject = serde_json::from_str(&row.get::<_, String>(0)?)?;
        previous.insert(s.subject_id.clone(), s);
    }
    Ok(previous)
}

fn save(
    db: &Connection,
    views: &[Subject],
    prior: &BTreeMap<String, Subject>,
    cursor: &str,
    at: Moment,
    records: &[Record],
) -> Result<(i64, String)> {
    let mut old = prior.keys().collect::<BTreeSet<_>>();
    let mut changed = Vec::new();
    let mut fingerprints = BTreeMap::new();
    for view in views {
        old.remove(&view.subject_id);
        let prior = prior.get(&view.subject_id);
        let value = serde_json::to_string(view)?;
        fingerprints.insert(
            blake3::hash(view.subject_id.as_bytes())
                .to_hex()
                .to_string(),
            blake3::hash(value.as_bytes()).to_hex().to_string(),
        );
        if prior != Some(view) {
            changed.push((view, reason(prior, view), value));
        }
    }
    let latest = db
        .query_row(
            "SELECT generation,as_of,source_cursor FROM snapshot ORDER BY generation DESC LIMIT 1",
            [],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;
    if changed.is_empty()
        && old.is_empty()
        && let Some((generation, stamp, previous)) = latest
        && previous == cursor
    {
        return Ok((generation, stamp));
    }
    // An old snapshot must not grant a view of resources that stopped being visible.
    for id in old {
        forget_subject(db, id)?;
    }
    let stamp = String::from(at);
    db.execute(
        "INSERT INTO snapshot(scope_id,as_of,source_cursor,rule_version,current_view)
        SELECT scope_id,?1,?2,1,?3 FROM scope",
        params![stamp, cursor, serde_json::to_string(&fingerprints)?],
    )?;
    let generation = db.last_insert_rowid();
    for (view, reason, value) in changed {
        let trigger = records
            .iter()
            .rev()
            .find(|r| r.recorded_at == at && relevant(&r.receipt, view))
            .map(|r| {
                json!({"event_id":r.receipt.event_id,"observed_at":r.receipt.observed_at,
                "source_ref":r.receipt.source_ref,"supersedes":r.receipt.supersedes})
                .to_string()
            });
        db.execute(
            "UPDATE subject SET active=0 WHERE subject_id=?1 AND active=1",
            [&view.subject_id],
        )?;
        db.execute(
            "INSERT INTO subject VALUES(?1,?2,?3,?4,1,?5,?6,?7,?8)",
            params![
                view.subject_id,
                view.revision,
                view.kind,
                view.display_name,
                generation,
                reason,
                trigger,
                value
            ],
        )?;
    }
    Ok((generation, stamp))
}

fn retired(records: &[Record]) -> BTreeSet<&str> {
    records
        .iter()
        .filter_map(|e| e.receipt.supersedes.as_deref())
        .collect()
}

fn reusable(db: &Connection, project: &Project, key: &str, at: Moment) -> Result<bool> {
    let Some(next) = db
        .query_row(
            "SELECT recheck_at FROM read_state WHERE input_revision=?1",
            [key],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
    else {
        return Ok(false);
    };
    if let Some(t) = next
        && at >= Moment::try_from(t).map_err(|e| Error::Invalid(e.to_string()))?
    {
        return Ok(false);
    }
    feed::unchanged(db, project)
}

fn last_snapshot(db: &Connection) -> Result<(i64, String, String)> {
    Ok(db.query_row(
        "SELECT generation,as_of,source_cursor FROM snapshot ORDER BY generation DESC LIMIT 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?)
}

pub(crate) fn query(
    project: &Project,
    channels: &[Channel],
    subject: Option<&str>,
    since: Option<i64>,
) -> Result<Value> {
    let mut db = open(project, None)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let at = now();
    let file = feed::source(project)?;
    let source = file
        .as_ref()
        .map(|f| crate::adapters::file_revision::FileRevision::of(&f.metadata()?))
        .transpose()?;
    let unassigned = audit::sync(&tx, project, channels, at)?;
    let key = blake3::hash(&serde_json::to_vec(&(channels, source, &unassigned))?)
        .to_hex()
        .to_string();
    let hit = reusable(&tx, project, &key, at)?;
    let all = if hit && subject.is_none() {
        Vec::new()
    } else {
        let feed = if !hit {
            let feed = feed::load(&tx, project, file)?;
            feed::sync(&tx, &feed, at)?;
            Some(feed)
        } else {
            None
        };
        let directory = catalog::directory(&tx, channels)?;
        let records = records(&tx, &directory.visible)?;
        if let Some(feed) = feed {
            let retired = retired(&records);
            let active: Vec<_> = records
                .iter()
                .map(|e| &e.receipt)
                .filter(|e| {
                    !feed::withdrawn(e)
                        && (matches!(e.claim, Claim::Sample { .. })
                            || !retired.contains(e.event_id.as_str()))
                })
                .collect();
            let mut views = project_views(&directory, &feed, &active, &retired, at);
            let prior = previous(&tx)?;
            for view in &mut views {
                if view.kind == "model" && !view.data["config_id"].is_null() {
                    let old = prior
                        .get(&view.subject_id)
                        .filter(|s| s.data["config_id"] == view.data["config_id"]);
                    view.data["configured_at"] =
                        old.map_or_else(|| json!(at), |s| s.data["configured_at"].clone());
                }
            }
            let mut cursor = blake3::Hasher::new();
            cursor.update(unassigned.to_string().as_bytes());
            for r in &records {
                cursor.update(r.receipt.event_id.as_bytes());
                cursor.update(&[0]);
            }
            let cursor = cursor.finalize().to_hex().to_string();
            if let Err(error) = save(&tx, &views, &prior, &cursor, at, &records) {
                // Only fall back after scope and source checks. A partial transaction
                // must not advance a cursor or expose revoked titles or references.
                if prior.is_empty()
                    || views.len() != prior.len()
                    || views.iter().any(|v| !prior.contains_key(&v.subject_id))
                {
                    return Err(error);
                }
                tx.rollback()?;
                let (generation, as_of, cursor) = last_snapshot(&db)?;
                let last: Vec<_> = prior
                    .values()
                    .filter(|s| subject.is_none_or(|id| id == s.subject_id))
                    .collect();
                if subject.is_some() && last.is_empty() {
                    return Err(Error::Access);
                }
                return Ok(
                    json!({"schema_version":1,"scope":project.project_id().as_str(),"generation":generation,
                    "as_of":as_of,"evaluated_at":at,"rule_version":1,"source_cursor":cursor,
                    "stale":true,"sync_error":error.to_string(),"current":"unknown","last_known":last,
                    "subjects":[],"changes":[],"evidence":[],"has_updates":false,"unassigned_audits":null}),
                );
            }
            tx.execute("DELETE FROM read_state", [])?;
            if !feed.missing_documents {
                let recheck = active
                    .iter()
                    .filter_map(|e| e.expires())
                    .filter(|end| *end > at)
                    .min();
                tx.execute(
                    "INSERT INTO read_state VALUES(1,?1,?2)",
                    params![key, recheck.map(String::from)],
                )?;
            }
        }
        records
    };
    let (generation, as_of, cursor) = last_snapshot(&tx)?;
    let mut stmt=tx.prepare("SELECT current_view FROM subject WHERE active=1 AND (?1 IS NULL OR subject_id=?1) ORDER BY subject_id")?;
    let views = stmt
        .query_map([subject], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    let mut views = views
        .iter()
        .map(|s| serde_json::from_str::<Subject>(s))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if subject.is_some() && views.is_empty() {
        tx.commit()?;
        return Err(Error::Access);
    }
    views.sort_by(|a, b| {
        a.kind
            .cmp(&b.kind)
            .then_with(|| {
                a.data["provider"]
                    .as_str()
                    .cmp(&b.data["provider"].as_str())
            })
            .then_with(|| {
                a.data["config_id"]
                    .is_null()
                    .cmp(&b.data["config_id"].is_null())
            })
            .then_with(|| a.display_name.cmp(&b.display_name))
    });
    let history = since.map(|start| changes(&tx, &views, start)).transpose()?;
    let evidence = subject.map(|_| details(&all, &retired(&all), &views[0], at));
    if since.is_some() && subject.is_none() {
        views.clear()
    }
    let response = json!({"schema_version":1,"scope":project.project_id().as_str(),"generation":generation,
        "as_of":as_of,"evaluated_at":at,"rule_version":1,"has_updates":since.is_some_and(|s|s<generation),
        "source_cursor":cursor,"stale":false,"subjects":views,"changes":history,"evidence":evidence,
        "unassigned_audits":(subject.is_none() && since.is_none()).then_some(unassigned)});
    tx.commit()?;
    Ok(response)
}
