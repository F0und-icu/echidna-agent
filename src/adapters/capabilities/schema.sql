PRAGMA foreign_keys=ON;
PRAGMA secure_delete=ON;
CREATE TABLE IF NOT EXISTS scope (
  singleton INTEGER PRIMARY KEY CHECK (singleton=1),
  scope_id TEXT NOT NULL UNIQUE,
  schema_version INTEGER NOT NULL
);
-- Sparse operator audit. No command text, output, terminal input or authority.
CREATE TABLE IF NOT EXISTS command_observation (
  session_id TEXT NOT NULL,
  source_id TEXT NOT NULL,
  call_id TEXT NOT NULL,
  observed_at TEXT NOT NULL,
  plan_fingerprint TEXT NOT NULL,
  facts TEXT,
  PRIMARY KEY(session_id,source_id,call_id)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS evidence (
  scope_id TEXT NOT NULL REFERENCES scope(scope_id),
  event_id TEXT PRIMARY KEY,
  source_kind TEXT NOT NULL,
  source_event_id TEXT NOT NULL,
  subject_id TEXT NOT NULL,
  revision TEXT NOT NULL,
  claim TEXT NOT NULL,
  sample_id TEXT,
  source_ref TEXT NOT NULL,
  observed_at TEXT NOT NULL,
  recorded_at TEXT NOT NULL,
  valid_until TEXT,
  supersedes TEXT,
  rule_version TEXT,
  session_id TEXT,
  value TEXT NOT NULL,
  UNIQUE(scope_id,source_kind,source_event_id,subject_id,revision,claim)
);
CREATE INDEX IF NOT EXISTS evidence_subject ON evidence(subject_id);
CREATE INDEX IF NOT EXISTS evidence_session ON evidence(session_id);
CREATE TABLE IF NOT EXISTS dependency_refs (
  dependency TEXT NOT NULL,
  event_id TEXT NOT NULL REFERENCES evidence(event_id) ON DELETE CASCADE,
  PRIMARY KEY(dependency,event_id)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS catalog (
  channel TEXT PRIMARY KEY,
  checked_at TEXT NOT NULL,
  state TEXT NOT NULL,
  complete_at TEXT,
  models TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS audit_cursor (
  session_id TEXT PRIMARY KEY,
  revision TEXT NOT NULL,
  checkpoint TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS audit (
  event_id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL,
  provider TEXT NOT NULL,
  alias TEXT NOT NULL,
  occurred_at TEXT NOT NULL,
  input_tokens INTEGER,
  output_tokens INTEGER
);
CREATE INDEX IF NOT EXISTS audit_session ON audit(session_id);
CREATE TABLE IF NOT EXISTS document_cursor (
  id TEXT PRIMARY KEY,
  path TEXT NOT NULL,
  file_revision TEXT NOT NULL,
  content_revision TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS removed_source (
  digest BLOB PRIMARY KEY
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS pending_attempt (
  event_id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL,
  receipt TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS read_state (
  singleton INTEGER PRIMARY KEY CHECK(singleton=1),
  input_revision TEXT NOT NULL,
  recheck_at TEXT
);
CREATE TABLE IF NOT EXISTS snapshot (
  generation INTEGER PRIMARY KEY AUTOINCREMENT,
  scope_id TEXT NOT NULL REFERENCES scope(scope_id),
  as_of TEXT NOT NULL,
  source_cursor TEXT NOT NULL,
  rule_version INTEGER NOT NULL,
  current_view TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS subject (
  subject_id TEXT NOT NULL,
  revision TEXT NOT NULL,
  kind TEXT NOT NULL,
  display_name TEXT NOT NULL,
  active INTEGER NOT NULL,
  generation INTEGER NOT NULL REFERENCES snapshot(generation),
  reason TEXT NOT NULL,
  cause TEXT,
  current_view TEXT NOT NULL,
  PRIMARY KEY(subject_id,generation)
);
CREATE INDEX IF NOT EXISTS current_subject ON subject(active,generation);
