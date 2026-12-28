//! Bounded, volatile display of the original Agent processes. No input handle
//! or independent reader is handed to the workbench.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Serialize;
use tokio::sync::watch;

use super::super::{ToolRegistry, output::lock_captured_output};
use super::{PtySessionId, PtySessionStatus, PtySessionTable, lock_table};

#[derive(Serialize)]
pub(crate) struct PtyView {
    pty_session_id: PtySessionId,
    program: String,
    cwd: String,
    pid: Option<u32>,
    status: PtySessionStatus,
    exit_code: Option<i32>,
    exit_reason: Option<String>,
    observed_bytes: u64,
    read_error: Option<String>,
    data: String,
}

pub(crate) struct PtyMonitor {
    sessions: Arc<Mutex<PtySessionTable>>,
    changed: watch::Receiver<()>,
    sent: BTreeMap<PtySessionId, (PtySessionStatus, u64, bool)>,
}

impl ToolRegistry {
    pub(crate) fn pty_monitor(&self) -> PtyMonitor {
        PtyMonitor {
            sessions: self.ptys.sessions.clone(),
            changed: self.ptys.changed.subscribe(),
            sent: BTreeMap::new(),
        }
    }
}

impl PtyMonitor {
    pub(crate) async fn updates(&mut self) -> Option<Vec<PtyView>> {
        self.changed.changed().await.ok()?;
        let table = lock_table(&self.sessions);
        let mut updates = Vec::new();
        for (id, entry) in &table.entries {
            let output = lock_captured_output(&entry.output);
            let (observed_bytes, error) = output.observation();
            let state = (entry.status, observed_bytes, error.is_some());
            if self.sent.get(id) == Some(&state) {
                continue;
            }
            self.sent.insert(id.clone(), state);
            let bytes = output.pty_preview();
            let read_error = error.map(str::to_owned);
            drop(output);
            let completion = entry.completion.as_ref();
            updates.push(PtyView {
                pty_session_id: id.clone(),
                program: entry.program.clone(),
                cwd: entry.cwd.clone(),
                pid: entry.pid,
                status: entry.status,
                exit_code: completion.and_then(|c| c.exit_code),
                exit_reason: completion.map(|c| c.exit_reason.clone()),
                observed_bytes,
                read_error,
                data: STANDARD.encode(bytes),
            });
        }
        Some(updates)
    }
}
