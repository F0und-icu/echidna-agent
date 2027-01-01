# Chat display protocol v1

A TUI or local Web backend can start Echidna as a child process in an initialized project and read its stdout as UTF-8 JSON Lines.

```sh
echidna --config provider.toml chat --output-format jsonl
```

Every line is one flushed JSON object with `v: 1` and a `type`. Newlines inside strings are JSON escapes. Consumers can ignore unfamiliar event types and fields within v1. Supply ordinary Chat lines and commands on stdin. JSONL uses sequential line input even on a TTY. After `input.mode=task` the child can accept the next line. During processing, a line waits for the next input read. Send SIGINT to request interruption of the running turn. On `input.mode=paste`, finish a multiline input with `/end` on its own line. Process exit ends the stream. Keep stderr separate for command-line errors and process diagnostics, and check the exit code.

On macOS and Linux, different JSONL children can run different Sessions
in the same project. Only one child may drive a given Session. To keep a
task running in the background, keep its stdin open and drain its stdout.
When the user returns, show the same child's events. Starting another
child with `--resume` for that active Session will fail. Interactive
terminal Chat and project maintenance still require exclusive access.

Before sending `/session release`, inspect the JSON object in the `message.text`
response to `/agent`. Only `session_release: true` advertises support; an absent
or different value means unsupported. Older versions can treat an unknown command
as a model input, so do not probe by sending the command itself.

The same `/agent` response advertises `host_context: true` when `/host context`
is supported. At a task input boundary send `/host context {"text":"..."}`
with a non-empty JSON string. Wait for an applied `host_context` record and the
following task input before submitting the user text. A changed context requires
a completed Turn; an identical context is an acknowledged no-op. A stopped
state rejects the command. Pending images remain queued. Older binaries must
not be probed with the unknown command. A changed context writes a
`session.host_context_applied` Event; older binaries cannot resume a Session
containing it and need a compatible newer binary.

| Type | Fields and meaning |
| --- | --- |
| `session` | `session_id`, `disposition` (`started` or `resumed`). A session switch emits a new record. |
| `context_capacity` | A volatile estimate for `session_id`. The `phase` is `accepted`, `settled`, `refreshed`, `stopped`, `compacting`, `compacted` or `deferred`. A non-null `report` gives the check (`stage`), input demand (`needed`), nullable `delivery`, `budget` and fragment `components`. Subtract the output and tool-loop reserves from the window to obtain the input limit. Plan and delivery costs overlap. Discard estimates on Session or model changes and disconnect. Use reported Provider usage for billing. |
| `resume_history_start`, `resume_history_item`, `resume_history_end` | On successful JSONL startup with `--resume`, after `session` and before the first task input, one complete ordered batch reuses the Session export transcript. Each record has `session_id`; item records carry zero-based `index` and an export-shaped `item`; end has `count`. The batch may be empty. Check identity, contiguous indices and end count before using it. A missing end is an incomplete batch, not an empty transcript. Older binaries emit no batch. A same-process `/resume` does not emit a batch or replace live presentation. |
| `session_release` | `session_id`, `status` (`released` or `rejected`) and `message`. Send `/session release` at `input.mode=task`. A rejection retains the process; wait for the next task input. A release acknowledges the boundary; wait for the process to exit successfully before treating resources as released. Running or stopping Jobs/PTYs, queued images, and incomplete or recovery-required Turns reject release. |
| `host_context` | `session_id`, `status` (`applied` or `rejected`), `message` and `revision` (BLAKE3 of the applied UTF-8 text or null on rejection). Applied includes unchanged text. The Session event records changes, while user History and model admission remain unchanged by this control. |
| `model_reload` | `session_id`, `status` (`applied` or `rejected`), `message`, active primary `model` and nullable `reasoning_effort`, `vision_mode`, nullable dedicated `vision_model` and `vision_reasoning_effort`, `model_request_limit_per_turn` (0 means unlimited), `auto_compact`, nullable configured `compaction_reasoning_effort` and `task_selection_reasoning_effort`. Sorted arrays report `configured_mcp_servers` (active TOML IDs before project overrides), `mcp_servers` (connection IDs) and `mcp_tools` (local tool names). Both outcomes report the active values. Wait for the following `input.mode=task` before sending another command. |
| `input` | `mode` is `task`, `processing` or `paste`. A task prompt with `active_processes: true` still owns Jobs or PTYs. Keep that child alive when switching views. A task prompt can carry `recovery` while normal task input is blocked. For `resume`, send `/resume` to rebuild the provider session. For `context`, inspect `/context` or request `/compact`. Neither operation replays the stopped task. Wait for the next task prompt without `recovery` before sending a new task. |
| `pty` | A volatile read-only observation for this `session_id` and `pty_session_id`. Match the handle to the Session's recorded start. `program`, launch `cwd`, nullable `pid`, `status`, nullable `exit_code`, `exit_reason` and `read_error` describe the direct process. `active_processes` includes Jobs and PTYs. `data` is a base64 snapshot of the last up to 32768 bytes ending at `observed_bytes` (exclusive). Snapshots may overlap or have gaps. Updates are coalesced and may arrive between Turns. Discard live state when the Session changes or disconnects. No input, resize or replay action is implied. |
| `input.mcp` | At each task prompt the child reports the servers loaded in this Chat, sorted by `name`. Each entry has `scope` (`session` or `project`), `active_version` (0 for inherited TOML), `enabled`, `transport` (`stdio` or `http`), `protocol_version`, `connection` (`ready`, `closed`, `unknown` or `disconnected`) and discovered `tool_count`. An empty array means no servers are loaded. Children predating Session registrations omit `scope` and report positive versions only for project entries. Earlier builds can omit the whole array. This observation performs no probe. Saved settings can differ from the active catalog. |
| `assistant_delta` | Append `text` to the assistant's draft. Preserve embedded whitespace. |
| `sample` | `role`, process-local `request_id` and `state` (`started`, `completed`, `rejected` or `interrupted`). Use the primary sample boundary to mark abandoned draft output. Completion here refers to the Provider stream. |
| `turn` | `state` is `completed`, `cancelled` or `stopped`. Wait for the next input event before soliciting a new task. |
| `tool` | `call_id`, `name`, `stage`, `status`, readable bounded `text`. Stages are `started`, `checkpointed` (persisted child), `recorded` (receipt available) and `unknown`. Status is `succeeded`, `failed` or `cancelled` for observed outcomes, otherwise null. A reused receipt can appear without a fresh start. |
| `previews_skipped` | `count` of tool display frames dropped under backpressure. A missing preview leaves the outcome unknown to the viewer. |
| `usage` | `role`, durable request `audit_id` and `usage` with `input_tokens`, `output_tokens` and optional `cached_input_tokens`, `reasoning_output_tokens`. Each optional count is a subset of its total. |
| `timing` | With `--debug`, `phase`, `stage_ms`, `turn_ms` from a CLI timing checkpoint. |
| `model_log` | `role`, nullable `request_id` and display `text` fragments for Provider diagnostics. `--debug` enables the same request content views as terminal mode. |
| `model_request` | With `--debug`, `role`, process-local `request_id`, `phase: prepared_for_send`, actual encoded `model`, `delivery` (`full` or `incremental`) and `content`. Responses content includes `instructions`, ordered `input`, optional `text` and `previous_response_id`. Chat Completions always uses full delivery with ordered `messages` and nullable `response_format`. `omitted` identifies tool definitions, image payloads, opaque continuation and other request fields. `truncated` is false. The projection records preparation immediately before send. It does not confirm transmission. |
| `model_response` | With `--debug`, `role` and `request_id` identify the attempt. `kind` is `text_delta`, `reasoning_delta`, `reasoning_item`, `reasoning_summary`, `tool_call`, `response_status`, or `response_error`. Text and summary are actual decoded observations; summary chunks are suffixes, with `starts_part` identifying a new part. A reasoning item has `matches_deltas`, and a tool call has `call` with `call_id`, `name`, and `arguments`. Tool calls are not proof of execution. `response_status.status` is the observed HTTP status. `response_error` has `category` (`http_error`, `protocol_rejected`, `provider_rejected`, or `omitted`) and actual `text` or an explicit omission reason. |
| `mcp`, `diagnostic`, `message` | Display `text` for MCP lifecycle, other diagnostics and ordinary CLI messages respectively. |
| `error` | A Chat failure, including startup errors after CLI argument parsing. `text` explains the failure. Once the writer flushes the record, the CLI reports it only on stdout. Fatal exits still return a nonzero code. Keep stderr available for CLI parsing and output failures. |

The stream is a live display. Read it continuously. Regular output applies pipe backpressure. Tool previews share a bounded queue and can be skipped while execution proceeds. Use the existing Session export for a durable transcript.

The `model_reload` record includes the Session default `task_selection`.
Only an applied acknowledgement establishes a change for subsequent Chat
inputs. Command Map always reports a false default. When `/agent` advertises
`map_task_selection: true`, its JSONL host may start one selected instruction
with `/paste --task-selection` and finish it with `/end`. Plain inputs and
ordinary `/paste` use local continuation without a selector sample. The
control line stays out of history. The choice ends with that input.

On Unix a successful `start_pty` can reserve one `companion_id`. A matching
`pty` event or successful companion poll/stop confirms the second process.
The latter records `companion.parent`, `companion.program` and nullable
`companion.pid`. Keep separate byte cursors. Never infer a live process
from a reservation or from terminal text.

At a completed idle boundary, `/model reload <absolute config path>` changes
the configured model while retaining the Session and Agent. The candidate may
change model composition, Provider connection/auth, MCP configuration, per-Turn
request limit, auto compaction and scoped compaction/task-selection efforts, but
not prompt or Agent definition paths or context budget. Changed MCP servers are
started and their catalog validated before applying; failure retains the current
clients. Update prompt content through `/agent reload`. Pending images, stopped
Turns and cancelled Turns prevent the change. After cancellation, complete a new
Turn or reopen the Session before reloading. Running Jobs and
PTYs retain their existing handles and continue through the change.
The old Provider's volatile continuation is retired; the next request starts a
fresh ProviderSession. A rejected reload leaves the active model unchanged.
Successful reload adds a Session event that older Echidna binaries do not
understand; use a binary with model-reload support to reopen that Session.

The [native MCP controls](setup.en.md#manage-project-mcp-servers)
use ordinary Tool events. A registration with `scope=session` follows this
Session across restarts. A successful `mcp_reload` switches the active Chat's
catalog after the current batch finishes. It retains the existing model and
ProviderSession. A background Chat keeps its own connections until it reloads.
Use `mcp_status` to compare saved and active versions, and `tool_search` to
activate a newly discovered tool in the current Turn.

Each physical attempt starts a new process-local request ID, including retries.
Combine it with the child process identity across invocations. `sample` starts
before the request observation and ends with `completed`, `rejected`, or
`interrupted`; interrupted can include transport failure or cancellation.
These states describe the Provider stream, not an accepted or committed Turn.
Summary is shown only if the Provider actually returns it. Debug is available in
both normal and release builds; neither structured content event is sent without it.
Detailed task-index and context-read counters remain terminal debug output and
are not emitted as unstructured diagnostics in JSONL mode.
Input retains the encoded message, function call, function output and reasoning
item shapes; it is not limited to role-bearing messages. An omitted image or
opaque item retains its position and carries an `omitted` marker. Summary chunks
are separate from plaintext reasoning; `matches_deltas` prevents a completed
reasoning item already shown as deltas from being displayed twice.

### Minimal consumer

This Python client sends one task, renders assistant text as it arrives and exits when the next task prompt becomes available. Run it from the project directory with `echidna` on PATH and a local `provider.toml`.

```python
import json
import subprocess

with subprocess.Popen(
    ["echidna", "--config", "provider.toml", "chat", "--output-format", "jsonl"],
    stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, encoding="utf-8",
) as chat:
    commands = iter(["Summarize note.txt.", "/exit"])
    for line in chat.stdout:
        event = json.loads(line)
        if event["type"] == "input" and event["mode"] == "task":
            print(next(commands), file=chat.stdin, flush=True)
        elif event["type"] == "assistant_delta":
            print(event["text"], end="", flush=True)
    raise SystemExit(chat.wait())
```
