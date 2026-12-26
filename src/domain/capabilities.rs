//! Project-local evidence. No dependency on chat content, clocks or model execution.

mod quality;
pub(crate) use quality::assess;

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub(crate) struct Moment(pub OffsetDateTime);

impl TryFrom<String> for Moment {
    type Error = time::error::Parse;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        OffsetDateTime::parse(&value, &Rfc3339).map(|t| Self(t.to_offset(UtcOffset::UTC)))
    }
}

impl From<Moment> for String {
    fn from(value: Moment) -> Self {
        value
            .0
            .format(&Rfc3339)
            .expect("UTC timestamp in the RFC 3339 range")
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Channel {
    pub id: String,
    pub provider: String,
    pub protocol: &'static str,
    pub alias: String,
    pub config_id: String,
    pub mapping: String,
    pub configured: Value,
}

impl Channel {
    pub fn model_id(&self, alias: &str) -> String {
        format!("model:{}:{alias}", self.id)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Sources {
    pub schema_version: u16,
    pub scope_id: String,
    #[serde(default)]
    pub documents: Vec<Document>,
    #[serde(default)]
    pub activities: Vec<Activity>,
    #[serde(default)]
    pub evidence: Vec<Receipt>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Document {
    pub id: String,
    pub name: String,
    pub path: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Activity {
    pub id: String,
    pub name: String,
    pub document: String,
    pub field: String,
    pub modality: String,
    pub condition: String,
    pub output: String,
    pub acceptance: String,
    pub rule_version: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Identity {
    pub vendor: String,
    pub canonical_id: String,
    pub version: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(deny_unknown_fields)]
pub(crate) struct Attribution {
    pub model: String,
    pub revision: String,
    pub config_id: String,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Basis {
    IndependentCheck,
    UserConfirmation,
    ModelOutput,
    Withdrawal,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Success,
    RateLimited,
    CredentialRestricted,
    ImageRejected,
    Failed,
    Interrupted,
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Claim {
    Binding {
        model: String,
        identity: Identity,
    },
    Permission {
        model: String,
        allowed: bool,
    },
    Service {
        model: String,
        outcome: Outcome,
        latency_ms: Option<u64>,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
    },
    Field {
        document: String,
        revision: String,
        field: String,
        location: String,
        basis: Basis,
        value: String,
    },
    Sample {
        activity: String,
        document: String,
        revision: String,
        condition: String,
        rule_version: String,
        attribution: Option<Attribution>,
        sample_id: String,
        schema_valid: Option<bool>,
        basis: Basis,
        correct: Option<bool>,
    },
    Public {
        identity: Identity,
        metric: String,
        condition: String,
        result: String,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Receipt {
    pub event_id: String,
    pub source_ref: String,
    pub observed_at: Moment,
    pub valid_until: Option<Moment>,
    pub supersedes: Option<String>,
    pub claim: Claim,
}

impl Receipt {
    pub fn expires(&self) -> Option<Moment> {
        match self.claim {
            Claim::Service {
                outcome: Outcome::RateLimited,
                ..
            } => self.valid_until,
            Claim::Service { .. } => self
                .valid_until
                .or_else(|| Some(Moment(self.observed_at.0 + Duration::minutes(15)))),
            Claim::Public { .. } => self
                .valid_until
                .or_else(|| Some(Moment(self.observed_at.0 + Duration::days(1)))),
            _ => self.valid_until,
        }
    }

    pub fn stale(&self, now: Moment) -> bool {
        self.expires().is_some_and(|end| end <= now)
    }

    pub fn order(&self) -> (Moment, &str) {
        (self.observed_at, &self.event_id)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub(crate) struct Gap {
    pub field: String,
    pub reason: String,
    pub needs: String,
}

impl Gap {
    pub fn new(field: &str, reason: &str, needs: &str) -> Self {
        Self {
            field: field.into(),
            reason: reason.into(),
            needs: needs.into(),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub(crate) struct Subject {
    pub subject_id: String,
    pub kind: String,
    pub revision: String,
    pub display_name: String,
    pub state: String,
    pub data: Value,
    pub unknown: Vec<Gap>,
}

pub(crate) fn field_facts(
    revision: &str,
    evidence: &[&Receipt],
    expected: BTreeSet<&str>,
    now: Moment,
) -> (BTreeMap<String, Value>, Vec<Gap>) {
    let mut fields = BTreeMap::new();
    let mut gaps = Vec::new();
    for name in expected {
        let mut values = BTreeSet::new();
        let mut refs = Vec::new();
        let mut missing = "unverified";
        let mut current = false;
        let mut last = None;
        for e in evidence {
            let Claim::Field {
                revision: original,
                field,
                value,
                basis,
                ..
            } = &e.claim
            else {
                continue;
            };
            if field != name || *basis == Basis::ModelOutput {
                continue;
            }
            if original != revision {
                if missing == "unverified" {
                    missing = "mismatch";
                }
            } else {
                // A validity deadline does not retract contrary evidence.
                values.insert(value);
                refs.push(&e.event_id);
                current |= !e.stale(now);
                last = Some(e.observed_at);
                missing = "stale";
            }
        }
        let (state, value) = if values.len() > 1 {
            ("conflict", None)
        } else if current {
            ("confirmed", values.first().copied())
        } else {
            ("unknown", None)
        };
        if state != "confirmed" {
            gaps.push(Gap::new(
                name,
                if state == "conflict" {
                    "conflict"
                } else {
                    missing
                },
                if state == "conflict" {
                    "Explicit correction or withdrawal"
                } else {
                    "Independent check of this revision"
                },
            ));
        }
        let mut fact = json!({"state":state,"value":value,"evidence_refs":refs});
        if state == "unknown"
            && let Some(observed_at) = last
        {
            fact["last_known"] = json!({"value":values.first(),"observed_at":observed_at});
        }
        fields.insert(name.to_owned(), fact);
    }
    (fields, gaps)
}

pub(crate) fn service(evidence: &[&Receipt], now: Moment) -> (Value, Vec<Gap>) {
    let mut attempts = Vec::new();
    let mut input = None;
    let mut output = None;
    let mut success = None;
    for e in evidence {
        if let Claim::Service {
            outcome,
            input_tokens,
            output_tokens,
            ..
        } = e.claim
        {
            attempts.push(*e);
            if outcome == Outcome::Success {
                success = Some(e.observed_at);
            }
            if let Some(n) = input_tokens {
                *input.get_or_insert(0u128) += u128::from(n);
            }
            if let Some(n) = output_tokens {
                *output.get_or_insert(0u128) += u128::from(n);
            }
        }
    }
    let mut current = "unconfirmed";
    let mut reason = "unobserved";
    let mut latency = Vec::new();
    let mut last = Value::Null;
    if let Some(e) = attempts.last() {
        let Claim::Service { outcome, .. } = e.claim else {
            unreachable!()
        };
        last = json!({"outcome":outcome,"observed_at":e.observed_at,"valid_until":e.expires(),"event_id":e.event_id});
        if e.stale(now) {
            reason = "stale";
        } else {
            reason = "unverified";
            current = match outcome {
                Outcome::Success => "recent_success",
                Outcome::RateLimited if e.valid_until.is_none() => "unconfirmed",
                Outcome::RateLimited => "rate_limited",
                Outcome::CredentialRestricted => "credential_restricted",
                Outcome::ImageRejected => "image_rejected",
                Outcome::Failed => "recent_failure",
                Outcome::Interrupted => "unconfirmed",
            };
        }
        latency = attempts
            .iter()
            .rev()
            .filter_map(|e| match e.claim {
                Claim::Service { latency_ms, .. } => latency_ms,
                _ => None,
            })
            .take(2)
            .collect();
    }
    let mut gaps = Vec::new();
    if current != "recent_success" {
        gaps.push(Gap::new(
            "recent_success",
            reason,
            "A new completed request on this channel",
        ));
    }
    (
        json!({"current":current,"attempts":attempts.len(),"last":last,"last_success":success,
           "input_tokens":input,"output_tokens":output,"last_latency_ms":latency.first(),"previous_latency_ms":latency.get(1)}),
        gaps,
    )
}
