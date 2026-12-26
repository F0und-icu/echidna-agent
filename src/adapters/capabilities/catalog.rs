//! Cache only complete, already-requested catalogs. The cache is never a
//! configuration input or an authorization decision.
use super::*;
use crate::domain::capabilities::Identity;

#[derive(Deserialize, Serialize)]
struct Entry {
    // A complete catalog may drop an alias and later bring it back. Keep the
    // epoch, never the old declaration, during that gap.
    model: Option<CatalogModel>,
    epoch: u64,
    changed_at: Option<Moment>,
}

struct Catalog {
    state: String,
    checked_at: Option<String>,
    complete_at: Option<String>,
    models: BTreeMap<String, Entry>,
}

pub(super) struct Directory<'a> {
    catalogs: Vec<(&'a Channel, Catalog)>,
    pub visible: BTreeSet<String>,
}

impl Catalog {
    fn aliases<'a>(&'a self, channel: &'a Channel) -> BTreeSet<&'a String> {
        let mut aliases = BTreeSet::from([&channel.alias]);
        aliases.extend(
            self.models
                .iter()
                .filter_map(|(name, e)| e.model.as_ref().map(|_| name)),
        );
        aliases
    }
}

pub(super) fn directory<'a>(db: &Connection, channels: &'a [Channel]) -> Result<Directory<'a>> {
    let mut visible = BTreeSet::new();
    let mut catalogs = Vec::new();
    for channel in channels {
        let catalog = read(db, &channel.id)?;
        visible.extend(
            catalog
                .aliases(channel)
                .into_iter()
                .map(|alias| channel.model_id(alias)),
        );
        catalogs.push((channel, catalog));
    }
    Ok(Directory { catalogs, visible })
}

fn read(db: &Connection, channel: &str) -> Result<Catalog> {
    let row = db
        .query_row(
            "SELECT state,checked_at,complete_at,models FROM catalog WHERE channel=?1",
            [channel],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?;
    Ok(match row {
        Some((state, checked, complete_at, models)) => Catalog {
            state,
            checked_at: Some(checked),
            complete_at,
            models: serde_json::from_str(&models)?,
        },
        None => Catalog {
            state: "unobserved".into(),
            checked_at: None,
            complete_at: None,
            models: BTreeMap::new(),
        },
    })
}

pub(crate) fn observe_catalog(
    channel: &str,
    models: Option<&[CatalogModel]>,
    started: Moment,
) -> Result<()> {
    let project = match Project::discover(&std::env::current_dir()?) {
        Ok(project) => project,
        Err(ProjectEventStoreError::ProjectNotFound { .. }) => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let _lease = project.acquire_runtime_lease(true)?;
    let mut db = open(&project, None)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let old = read(&tx, channel)?;
    if let Some(t) = old.checked_at
        && Moment::try_from(t).map_err(|e| Error::Invalid(e.to_string()))? > started
    {
        return Ok(());
    }
    let stamp = String::from(started);
    if let Some(models) = models {
        let mut entries = old.models;
        let present: BTreeSet<_> = models.iter().map(|m| &m.slug).collect();
        for (name, entry) in &mut entries {
            if !present.contains(name) && entry.model.take().is_some() {
                entry.epoch += 1;
                entry.changed_at = Some(started);
            }
        }
        for model in models {
            let entry = entries.entry(model.slug.clone()).or_insert(Entry {
                epoch: 1,
                model: None,
                changed_at: None,
            });
            if entry.model.as_ref().is_some_and(|old| {
                old.input_modalities != model.input_modalities
                    || old.context_window != model.context_window
                    || old.max_context_window != model.max_context_window
                    || old.default_reasoning_level != model.default_reasoning_level
                    || old.supported_reasoning_levels != model.supported_reasoning_levels
                    || old.supports_reasoning_summary_parameter
                        != model.supports_reasoning_summary_parameter
            }) {
                entry.epoch += 1;
                entry.changed_at = Some(started);
            }
            entry.model = Some(model.clone());
        }
        tx.execute(
            "INSERT OR REPLACE INTO catalog VALUES(?1,?2,'complete',?2,?3)",
            params![channel, stamp, serde_json::to_string(&entries)?],
        )?;
    } else {
        tx.execute(
            "INSERT INTO catalog VALUES(?1,?2,'unreadable',NULL,'{}')
            ON CONFLICT(channel) DO UPDATE SET state='unreadable',checked_at=excluded.checked_at",
            params![channel, stamp],
        )?;
    }
    tx.execute("DELETE FROM read_state", [])?;
    tx.commit()?;
    Ok(())
}

pub(super) fn profiles(
    directory: &Directory<'_>,
    records: &[&Receipt],
    at: Moment,
) -> Vec<Subject> {
    #[derive(Default)]
    struct Observations<'a> {
        binding: Option<(&'a Receipt, &'a Identity)>,
        permission: Option<(&'a Receipt, bool)>,
        attempts: Vec<&'a Receipt>,
    }
    // A catalog can have thousands of aliases. Index each observation once,
    // instead of scanning all deliveries and documents for each alias.
    let mut by_model = BTreeMap::<&str, Observations<'_>>::new();
    let mut references = BTreeMap::<String, Vec<Value>>::new();
    for &e in records {
        match &e.claim {
            Claim::Permission { model, allowed } => {
                by_model.entry(model).or_default().permission = Some((e, *allowed))
            }
            Claim::Binding { model, identity } => {
                by_model.entry(model).or_default().binding = Some((e, identity))
            }
            Claim::Service { model, .. } => by_model.entry(model).or_default().attempts.push(e),
            Claim::Public { identity, .. } => {
                references
                    .entry(version(identity))
                    .or_default()
                    .push(json!({
                        "claim":e.claim, "event_id":e.event_id, "observed_at":e.observed_at,
                        "valid_until":e.expires(), "state":if e.stale(at) {"stale"} else {"current"}
                    }));
            }
            _ => {}
        }
    }
    let mut models = Vec::new();
    for (channel, catalog) in &directory.catalogs {
        for alias in catalog.aliases(channel) {
            let id = channel.model_id(alias);
            let configured = alias == &channel.alias;
            let entry = catalog.models.get(alias);
            let declared = entry.and_then(|e| e.model.as_ref());
            let Observations {
                permission,
                binding,
                attempts,
            } = by_model.remove(id.as_str()).unwrap_or_default();
            let (service, mut unknown) = capabilities::service(&attempts, at);
            let boundary = entry.and_then(|e| e.changed_at);
            let binding =
                binding.filter(|(e, _)| boundary.is_none_or(|start| start <= e.observed_at));
            let identity = binding.filter(|(e, _)| !e.stale(at)).map(|(_, v)| v);
            let revision = identity.map_or_else(
                || {
                    let epoch = entry.map_or(1, |e| e.epoch);
                    // Expiry must not return the alias to its pre-binding cohort.
                    match binding {
                        Some((e, _)) => format!("unknown-{epoch}-after-{}", e.event_id),
                        None => format!("unknown-{epoch}"),
                    }
                },
                version,
            );
            let authorization = permission.filter(|(e, _)| !e.stale(at)).map(|(_, v)| v);
            if authorization.is_none() {
                unknown.push(Gap::new(
                    "authorization",
                    if permission.is_some() {
                        "stale"
                    } else {
                        "unverified"
                    },
                    "Current permission for this channel",
                ));
            }
            if identity.is_none() {
                unknown.push(Gap::new(
                    "version",
                    if binding.is_some() {
                        "stale"
                    } else {
                        "missing"
                    },
                    "A verified vendor, canonical ID and actual revision",
                ));
            }
            if declared.and_then(|m| m.input_modalities.as_ref()).is_none() {
                unknown.push(Gap::new(
                    "input_modalities",
                    "missing",
                    "Provider declaration, independent of configured inputs",
                ));
            }
            if declared.and_then(|m| m.context_window).is_none() {
                unknown.push(Gap::new(
                    "context_window",
                    "missing",
                    "Provider context window declaration",
                ));
            }
            if catalog.state == "unreadable" {
                unknown.push(Gap::new("catalog", "stale", "A complete catalog refresh"));
            }
            let public = references
                .get(&revision)
                .map(Vec::as_slice)
                .unwrap_or_default();
            if public.iter().all(|item| item["state"] == "stale") {
                unknown.push(Gap::new(
                    "external_results",
                    if public.is_empty() {
                        "missing"
                    } else {
                        "stale"
                    },
                    "Public references matching the exact identity",
                ));
            }
            let state = service["current"].as_str().unwrap().to_owned();
            let data = json!({
                "provider":channel.provider,"channel":channel.id,"protocol":channel.protocol,
                "alias":alias,"identity":identity,"authorization":authorization,
                "binding_event":binding.map(|(e,_)|&e.event_id),
                "authorization_event":permission.map(|(e,_)|&e.event_id),
                "config_id":configured.then_some(&channel.config_id),"mapping":configured.then_some(&channel.mapping),
                "configured":configured.then_some(&channel.configured),"declared":declared,
                "catalog":{"state":catalog.state,"checked_at":catalog.checked_at,"complete_at":catalog.complete_at},
                "service":service,"public":public
            });
            models.push(Subject {
                subject_id: id,
                kind: "model".into(),
                revision,
                display_name: alias.clone(),
                state,
                data,
                unknown,
            });
        }
    }
    models
}

fn version(id: &Identity) -> String {
    format!("{}/{}@{}", id.vendor, id.canonical_id, id.version)
}
