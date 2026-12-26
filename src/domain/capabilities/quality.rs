//! A delivered output has one sample identity even across attempts, reviewers and corrections.
use super::*;

#[derive(Default)]
struct Sample {
    formats: BTreeSet<bool>,
    checks: BTreeSet<bool>,
}

#[derive(Clone, Copy)]
struct Measurement {
    delivered_at: Moment,
    schema_valid: Option<bool>,
    correct: Option<bool>,
}

#[derive(Default)]
struct Cohort {
    samples: BTreeMap<String, Sample>,
    first: Option<Moment>,
    last: Option<Moment>,
}

impl Cohort {
    fn add(&mut self, id: &str, measurement: Measurement) {
        let sample = self.samples.entry(id.to_owned()).or_default();
        let when = measurement.delivered_at;
        self.first = Some(self.first.map_or(when, |first| first.min(when)));
        self.last = Some(self.last.map_or(when, |last| last.max(when)));
        sample.formats.extend(measurement.schema_valid);
        sample.checks.extend(measurement.correct);
    }

    fn metrics(&self) -> Value {
        let outputs = self.samples.len();
        let mut schema_valid = 0;
        let mut schema_known = 0;
        let mut checked = 0;
        let mut correct = 0;
        let mut conflicts = Vec::new();
        for (id, sample) in &self.samples {
            if sample.formats.len() == 1 {
                schema_known += 1;
                schema_valid += usize::from(sample.formats.contains(&true));
            }
            if sample.checks.len() == 1 {
                checked += 1;
                correct += usize::from(sample.checks.contains(&true));
            }
            if sample.checks.len() > 1 || sample.formats.len() > 1 {
                conflicts.push(id);
            }
        }
        json!({
            "outputs":outputs, "schema_valid":schema_valid, "schema_known":schema_known,
            "checked":checked, "correct_among_checked":correct,
            "coverage":(outputs>0).then(||checked as f64 / outputs as f64),
            "accuracy_all":(outputs>0 && checked==outputs).then(||correct as f64 / outputs as f64),
            "correct_bounds":(outputs>0).then_some([correct,correct+outputs-checked]),
            "unreviewed":outputs-checked, "conflicts":conflicts,
            "first_sample":self.first, "last_sample":self.last
        })
    }
}

fn quality_gaps(cohort: &Cohort, has_other: bool) -> Vec<Gap> {
    let mut gaps = Vec::new();
    if cohort.samples.is_empty() {
        gaps.push(Gap::new(
            "quality",
            if has_other { "mismatch" } else { "unobserved" },
            "Deliveries under the same version, settings, conditions and rule",
        ));
    } else {
        if cohort
            .samples
            .values()
            .any(|s| s.checks.len() > 1 || s.formats.len() > 1)
        {
            gaps.push(Gap::new(
                "verification",
                "conflict",
                "Resolve the contradictory checks",
            ));
        }
        if cohort.samples.values().any(|s| s.checks.len() != 1) {
            gaps.push(Gap::new(
                "accuracy_all",
                "unverified",
                "Independent checks for the remaining outputs",
            ));
        }
        if cohort.samples.values().any(|s| s.formats.len() != 1) {
            gaps.push(Gap::new(
                "format",
                "unverified",
                "Format checks for the remaining outputs",
            ));
        }
    }
    gaps
}

pub(crate) fn assess(
    activity: &Activity,
    document: &Subject,
    models: &[Subject],
    evidence: &[&Receipt],
    retired: &BTreeSet<&str>,
    now: Moment,
) -> Subject {
    let mut project = Cohort::default();
    let mut groups = BTreeMap::<(Option<Attribution>, &str, &str), Cohort>::new();
    let mut deliveries = BTreeMap::new();
    let mut measurements = BTreeMap::<&str, Measurement>::new();
    for receipt in evidence {
        let Claim::Sample {
            sample_id,
            schema_valid,
            correct,
            condition,
            rule_version,
            attribution,
            ..
        } = &receipt.claim
        else {
            continue;
        };
        // The export is in observation order. A correction updates only its
        // supplied fields, never the date of the delivery or another check.
        let original = receipt
            .supersedes
            .as_deref()
            .and_then(|id| measurements.get(id));
        let measurement = Measurement {
            delivered_at: *deliveries.entry(sample_id).or_insert(receipt.observed_at),
            schema_valid: schema_valid.or_else(|| original.and_then(|m| m.schema_valid)),
            correct: correct.or_else(|| original.and_then(|m| m.correct)),
        };
        measurements.insert(&receipt.event_id, measurement);
        if retired.contains(receipt.event_id.as_str()) || receipt.stale(now) {
            continue;
        }
        groups
            .entry((attribution.clone(), condition, rule_version))
            .or_default()
            .add(sample_id, measurement);
        if condition == &activity.condition && rule_version == &activity.rule_version {
            project.add(sample_id, measurement);
        }
    }
    let fact = &document.data["fields"][&activity.field];
    let mut gaps = quality_gaps(&project, !groups.is_empty());
    gaps.extend(
        document
            .unknown
            .iter()
            .filter(|gap| gap.field == activity.field)
            .cloned(),
    );
    let mut profiles = Vec::new();
    for model in models {
        let Some(config_id) = model.data["config_id"].as_str() else {
            continue;
        };
        let attribution = Attribution {
            model: model.subject_id.clone(),
            revision: model.revision.clone(),
            config_id: config_id.to_owned(),
        };
        let cohort = groups
            .remove(&(
                Some(attribution.clone()),
                &activity.condition,
                &activity.rule_version,
            ))
            .unwrap_or_default();
        let mut unknown = quality_gaps(&cohort, !project.samples.is_empty() || !groups.is_empty());
        let modalities = &model.data["declared"]["input_modalities"];
        let declared = modalities
            .as_array()
            .map(|modes| modes.iter().any(|m| m == &activity.modality));
        if declared.is_none() {
            unknown.push(Gap::new(
                "input",
                "missing",
                "A catalog declaration for the requested modality",
            ));
        }
        unknown.extend(
            model
                .unknown
                .iter()
                .filter(|gap| matches!(gap.field.as_str(), "authorization" | "recent_success"))
                .cloned(),
        );
        profiles.push(json!({"attribution":attribution, "alias":model.display_name,"provider":model.data["provider"],
            "declared_input":declared,"authorization":model.data["authorization"],"service":model.state,
            "quality":cohort.metrics(),"unknown":unknown}));
    }
    let other:Vec<_> = groups.into_iter().map(|((attribution,condition,rule),cohort)|{
        let matched = condition==activity.condition && rule==activity.rule_version && attribution.is_none();
        json!({"attribution":attribution,"condition":condition,"rule_version":rule,
            "applicability":if matched {"project_only"} else {"mismatch"},"quality":cohort.metrics()})
    }).collect();
    Subject {
        subject_id: format!("activity:{}", activity.id),
        kind: "activity".into(),
        revision: activity.rule_version.clone(),
        display_name: activity.name.clone(),
        state: if gaps.iter().any(|g| g.reason == "conflict") {
            "conflict"
        } else if gaps.is_empty() {
            "checked"
        } else {
            "incomplete"
        }
        .into(),
        data: json!({"definition":activity,"document_revision":document.revision,"fact":fact,
            "quality":project.metrics(),"models":profiles,"other_cohorts":other}),
        unknown: gaps,
    }
}
