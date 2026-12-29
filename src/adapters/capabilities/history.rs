//! Explain changes using only rows for subjects still in the caller's view.
use super::*;

pub(super) fn reason(previous: Option<&Subject>, next: &Subject) -> &'static str {
    let Some(old) = previous else {
        return "registered";
    };
    if old.revision != next.revision {
        return "revision_changed";
    }
    if next.kind == "model" {
        if old.data["config_id"] != next.data["config_id"] {
            return "configuration_changed";
        }
        if old.data["catalog"] != next.data["catalog"] {
            return "catalog_checked";
        }
        if old.data["service"]["last"] != next.data["service"]["last"] {
            return "request_observed";
        }
        if old.state != next.state {
            return "observation_expired";
        }
        if old.data["authorization"] != next.data["authorization"] {
            return "permission_changed";
        }
    }
    if next.state == "conflict" {
        return "conflicting_checks";
    }
    if next.kind == "activity" && old.data["document_revision"] != next.data["document_revision"] {
        return "document_changed";
    }
    "evidence_changed"
}

fn brief(view: &Subject) -> Value {
    let conclusion = match view.kind.as_str() {
        "model" => json!({"configured":view.data["configured"],"declared":view.data["declared"],
            "authorization":view.data["authorization"],"service":view.data["service"],"catalog":view.data["catalog"],
            "public":view.data["public"]}),
        "document" => view.data["fields"].clone(),
        _ => {
            json!({"quality":view.data["quality"],"fact":view.data["fact"],"document_revision":view.data["document_revision"],
                "models":view.data["models"]})
        }
    };
    json!({"revision":view.revision,"state":view.state,"conclusion":conclusion})
}

fn differences(field: &str, old: &Value, new: &Value, out: &mut Vec<Value>) {
    if old == new {
        return;
    }
    match (old, new) {
        (Value::Object(before), Value::Object(after)) => {
            for key in before.keys().chain(after.keys()).collect::<BTreeSet<_>>() {
                let path = if field.is_empty() {
                    key.to_owned()
                } else {
                    format!("{field}.{key}")
                };
                differences(&path, &old[key], &new[key], out);
            }
        }
        (Value::Array(before), Value::Array(after))
            if field == "models" && before.len() == after.len() =>
        {
            for (i, (left, right)) in before.iter().zip(after).enumerate() {
                differences(&format!("model_{}", i + 1), left, right, out);
            }
        }
        _ => out.push(json!({"field":field,"before":old,"after":new})),
    }
}

pub(super) fn changes(db: &Connection, subjects: &[Subject], since: i64) -> Result<Vec<Value>> {
    let mut changes = Vec::new();
    let mut stmt=db.prepare("SELECT s.generation,g.as_of,s.reason,s.current_view,s.cause FROM subject s JOIN snapshot g USING(generation)
        WHERE s.subject_id=?1 AND s.generation>=coalesce((SELECT max(generation) FROM subject WHERE subject_id=?1 AND generation<=?2),0)
        ORDER BY s.generation")?;
    for s in subjects {
        let mut rows = stmt.query(params![s.subject_id, since])?;
        let mut before: Option<Value> = None;
        while let Some(row) = rows.next()? {
            let generation: i64 = row.get(0)?;
            let after = brief(&serde_json::from_str(&row.get::<_, String>(3)?)?);
            if generation > since && before.as_ref() != Some(&after) {
                let mut delta = Vec::new();
                if let Some(old) = &before {
                    differences("revision", &old["revision"], &after["revision"], &mut delta);
                    differences("", &old["conclusion"], &after["conclusion"], &mut delta);
                }
                let cause = row
                    .get::<_, Option<String>>(4)?
                    .map(|c| serde_json::from_str::<Value>(&c))
                    .transpose()?;
                changes.push(json!({"subject_id":s.subject_id,"display_name":s.display_name,"generation":generation,
                    "at":row.get::<_,String>(1)?,"reason":row.get::<_,String>(2)?,"cause":cause,"before":before,"after":after,"differences":delta}));
            }
            before = Some(after);
        }
    }
    changes.sort_by_key(|v| std::cmp::Reverse(v["generation"].as_i64()));
    Ok(changes)
}
