//! Local read commands and one content-free observation per audited attempt.
//! The CLI admits an audit immediately before each stream, including retries.
use std::cell::RefCell;
use std::future::Future;
use std::path::Path;
use std::time::Instant;

use crate::adapters::capabilities;
use crate::adapters::project_event_store::Project;
use crate::domain::capabilities::{Channel, Claim, Moment, Outcome, Receipt};
use crate::domain::model::ModelUsage;
use crate::domain::request_audit::RequestAuditManifest;
use crate::{CliError, ProviderComposition, discover_current_project, print_json};

pub(crate) fn inspect(
    config: Option<&Path>,
    subject: Option<&str>,
    since: Option<u32>,
) -> Result<(), CliError> {
    let path = config.ok_or_else(|| CliError::Capabilities {
        message: "Supply --config for the current channel scope".into(),
    })?;
    let channels = ProviderComposition::load_config(path)?.channels();
    let project = discover_current_project()?;
    let _lease = project.acquire_runtime_lease(true)?;
    let result =
        capabilities::query(&project, &channels, subject, since.map(i64::from)).map_err(|e| {
            CliError::Capabilities {
                message: e.to_string(),
            }
        })?;
    print_json(&result)
}

struct Context {
    channels: Vec<Channel>,
    pending: Option<Attempt>,
}

tokio::task_local! { static CONTEXT: RefCell<Context>; }

pub(crate) async fn track<F: Future>(channels: Vec<Channel>, run: F) -> F::Output {
    CONTEXT
        .scope(
            RefCell::new(Context {
                channels,
                pending: None,
            }),
            run,
        )
        .await
}

pub(crate) fn reconfigure(channels: Vec<Channel>) {
    CONTEXT.with(|ctx| {
        *ctx.borrow_mut() = Context {
            channels,
            pending: None,
        }
    });
}

pub(crate) fn local(project: &Project, args: &str) -> Result<String, String> {
    let args: Vec<_> = args.split_whitespace().collect();
    let (subject, since) = match args.as_slice() {
        [] => (None, None),
        [id] => (Some(*id), None),
        ["--since", generation] => (
            None,
            Some(
                generation
                    .parse::<u32>()
                    .map(i64::from)
                    .map_err(|_| "Expected a snapshot generation")?,
            ),
        ),
        _ => return Err("Usage: /capabilities [subject-id | --since generation]".into()),
    };
    let view = CONTEXT
        .with(|context| capabilities::query(project, &context.borrow().channels, subject, since))
        .map_err(|e| e.to_string())?;
    serde_json::to_string_pretty(&view).map_err(|e| e.to_string())
}

pub(crate) fn admitted(project: &Project, session: &str, manifest: &RequestAuditManifest) {
    CONTEXT.with(|context| {
        let mut ctx = context.borrow_mut();
        let identity = manifest.model();
        let channel = ctx
            .channels
            .iter()
            .find(|c| c.provider == identity.provider_id)
            .expect("audited provider belongs to the validated configuration");
        ctx.pending = Some(Attempt {
            project: project.clone(),
            session: session.to_owned(),
            model: channel.model_id(&identity.model_id.to_string()),
            id: manifest.audit_event_id().as_str().to_owned(),
            start: Instant::now(),
            usage: None,
            status: None,
            until: None,
        });
    });
}

pub(crate) struct Attempt {
    project: Project,
    session: String,
    model: String,
    id: String,
    start: Instant,
    pub usage: Option<ModelUsage>,
    pub status: Option<u16>,
    pub until: Option<Moment>,
}

impl Attempt {
    pub(crate) fn audit_id(&self) -> &str {
        &self.id
    }

    pub fn begin() -> Option<Self> {
        CONTEXT
            .try_with(|ctx| ctx.borrow_mut().pending.take())
            .ok()
            .flatten()
    }

    pub fn finish(&self, completed: bool, rejected: bool) -> Result<(), capabilities::Error> {
        let outcome = match self.status {
            Some(429) => Outcome::RateLimited,
            Some(401 | 403) => Outcome::CredentialRestricted,
            _ if completed => Outcome::Success,
            Some(400..=599) => Outcome::Failed,
            _ if rejected => Outcome::Failed,
            _ => Outcome::Interrupted,
        };
        let receipt = Receipt {
            event_id: self.id.clone(),
            source_ref: self.id.clone(),
            observed_at: Moment(time::OffsetDateTime::now_utc()),
            valid_until: self.until,
            supersedes: None,
            claim: Claim::Service {
                model: self.model.clone(),
                outcome,
                latency_ms: Some(self.start.elapsed().as_millis() as u64),
                input_tokens: self.usage.map(|u| u.input_tokens),
                output_tokens: self.usage.map(|u| u.output_tokens),
            },
        };
        capabilities::observe_attempt(&self.project, &self.session, &receipt)
    }
}
