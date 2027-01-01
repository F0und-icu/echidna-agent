# Everyday use and long context

[Home](../README.en.md) · [简体中文](runtime.md)

[Interaction and Sessions](#interaction-and-sessions) · [Compaction and request budgets](#compaction-and-request-budgets) · [Model retries](#model-retries) · [Exports and diagnostics](#exports-and-diagnostics) · [Long-context capacity](#long-context-capacity)

---

## Interaction and Sessions

In an interactive terminal these shortcuts edit the current draft. Press Enter
to submit it. Word movement and deletion use whitespace as a separator, so you
can move across a path in one step.

| Shortcut | Action |
| --- | --- |
| Ctrl+A / Ctrl+E | Go to the start or end of the draft. |
| Ctrl+← / Ctrl+→ or Alt+B / Alt+F | Move one word left or right. |
| Ctrl+W | Erase adjacent whitespace on the left and the preceding word. |
| Ctrl+U / Ctrl+K | Erase from the cursor to the start or end of the draft. |

An external TUI or Web backend can consume Chat over stdin and stdout with `chat --output-format jsonl`. [Event fields and runnable Python example](chat-events.md)

List prior sessions or continue the latest session in a new process:

```sh
"$ECHIDNA_BIN" session list
"$ECHIDNA_BIN" --config "$HOME/.config/echidna/provider.toml" chat --resume latest
```

To select a research domain, add `--domain` after `chat` with one of
`source|web|mobile|binary`, for example `chat --domain binary`.
Domain guidance does not install analysis tools automatically.

| Interaction | Behavior |
| --- | --- |
| `/stop` or Ctrl+C | Request that the current turn stop. Completed operations are not undone; background jobs need separate handling. |
| `/paste` | Follow the prompt to enter a multiline task or additional material. |
| `/image PATH` | Append one local image to the next Turn's queue; repeated commands preserve order. |
| `/compact` | Ask the configured primary model for a tool-free handoff, then validate and compact context using a command-scoped request budget; unavailable while images are queued. |
| `/resume` | Rebuild the model session after a recoverable stop, keeping execution records intact. |
| `/context` | Inspect the local context estimate and the last successful plan. |
| `/exit` | Leave the interactive interface. |

Interrupting `run_command` / `run_commands` terminates and reaps the directly owned
local child, preserves captured output and child outcomes, and stops later launches.
Chat then returns to input or handles queued instructions. This does not undo effects
or imply that remote, background or descendant processes have stopped. Unknown outcomes
and persistence failures remain explicit errors; commands are not automatically replayed.

### Inspect command receipts

Run in the project directory, using IDs from the original Session.

```sh
"$ECHIDNA_BIN" session commands SESSION_ID
"$ECHIDNA_BIN" session commands SESSION_ID --call CALL_ID --json
```

Each batch member has its own row in request order. A direct process can exit with
code 0 and still have truncated output. Signal termination has a null exit code.
A wait deadline alone leaves the process outcome unconfirmed. Only recorded facts
can establish an interruption or a member that never started. A prompt, silence,
or a line of output cannot establish success or a need for input.

The read-only JSON projection uses `schema_revision: 2`. `call_end` describes the
invocation. `receipt_state` distinguishes saved, save failed, and missing records.
For a recorded cancellation or rejection before execution it is `not_applicable`.
The pre-execution result and its timestamp establish that the process never started.
`direct_process`, `exit_code`, and `signal` describe the immediate process.
`capture` covers retained output. `preview_truncated` describes the tool preview.
Use `scope_ref`, `call_id`, zero-based `child_index`, `receipt_ref`, and `evidence_ref`
to locate the source. `observed_at` is the original observation time.

Older logs are read without rewriting. A separate local audit table in the
capability index supplements facts absent from the original schema. Removing that
table loses those observations. Turning off this view requires no log migration.
One-shot command arguments and model-visible results are unchanged.

## Continue an interactive program in the same Session

Use `tool_search` with `pty` for a debugger, REPL or shell that needs state across steps.
Discover deferred tools again on a later Turn. The live Session keeps the same process.

1. Call `list_ptys({})` first. Use the exact `pty_session_id`. The program, launch directory
   and PID help identify the process but cannot substitute for its handle.
2. Use `start_pty` only for a fresh process. Declare the actual `resources` for concurrent
   work. Omitting them holds a global execution lease until the process exits.
3. Read with `poll_pty`. Pass the previous `next_offset` as `offset` and optionally set
   `wait_ms` from 0 to 5000 to wait for output or completion. Send input to that ID with
   `input_pty`, including a newline to submit a line. Use `resize_pty` if needed.
4. Exit the program and poll for completion, or use `stop_pty`. Stopping a Turn can
   leave a terminal running.

Stopping a Turn during `poll_pty` ends the wait and records a final observation.
In Command Map, a Session can keep a debugger open while claiming tasks, submitting
reports or reviewing them. Commands and file operations still respect resource leases.

The immutable capture retains the first 1 MiB. Beyond that ceiling, a volatile window
holds about 32 KiB of recent output. A returned `offset` greater than requested marks
a gap. Web only observes the selected Session. Changing tabs leaves the process alone.
After the runtime ends, history, checkpoints and `/resume` cannot revive an old handle.

On Unix, start a local script with
`start_pty({"argv":["sh","debug.sh"],"script_terminal":true})`.
Inside that script, `"$ECHIDNA_BIN" terminal -- python3 -m pdb example.py`
opens one additional Agent PTY in the original launch directory. Its process
uses the launch's declared resources. Both processes have separate handles,
input and byte offsets. The lease lasts through the last exit. The reserved
`companion_id` alone does not prove the script opened the terminal. Check
`list_ptys` or poll the exact handle. The launch grant expires on use or when
the script exits. It cannot attach to an existing desktop terminal.

`input_pty` reports the bytes written to the terminal. On macOS it paces
long input against the pending queue so the line editor can catch up.
An interruption or timeout can leave a prefix in the program. Inspect
`poll_pty` before doing anything else. Echidna never resends the tail.

## Using project knowledge and revisiting a plan

The paired workbench builds **Knowledge** from Command Map reports, reviews
and retained originals. A child can add observations, facts, hypotheses or
questions to a normal `report_submit`. Each entry cites an exact check.
Facts require an artifact cited by that check. Hypotheses remain unverified
after review. Sharing stays within the project.

For each task in `task_launch` or `task_advance` the commander chooses
`context_mode`. The default `shared` follows links in this mission.
`evidence_only` starts a fresh Session with original sources. Use
`independent` to start fresh with the assignment and the user's contract
without earlier findings. Both modes keep continuations of the same attempt.
Live processes stay in the Session that started them. Use `synthesis` to
compare conflicting accounts, their conditions and their sources.
The separate `task_selection` switch controls semantic selection.

To reuse material across missions, the commander can call `knowledge_search`
with the current `mission` and a `query`, then supply selected IDs in the
task's `knowledge_refs`. Use only original IDs for `evidence_only` and no
references for `independent`. Both sides of a dispute count toward the same
six cards in synthesis. Working hypotheses stay in their original mission.

Add `condition` to describe applicability. A file-backed claim can cite a
current entry in this mission via `relation` with a `target` ID and a `kind`
of `supports`, `refutes` or `invalidates`. A refutation preserves both accounts.
Invalidation requires a fact for the same subject and version. For a revision
of the same kind, subject and version use `supersedes` instead. The review
rechecks the target before applying the change. History remains available.

The workbench offers at most six cards per input. Chat looks them up when
**Context** is on. Command Map starts with explicit links and lets the
commander request semantic selection for an individual assignment. Cards
carry status, version and references. Use `context_read` with operation
`read` and a supplied `knowledge:E-…` to check the original text. The
excerpt covers up to 8 KiB. Open the retained original in the workbench
for binary data or the rest of a long file. Selection establishes neither
truth nor authority. A source can be checked repeatedly during that turn.
The next input gets its own shortlist. The call and its source result stay
in Session history and leave the automatic selection pool together.
Resuming a Session does not reissue its read grants.

The commander can extend the previous plan or publish an independent
route using `task_advance` with `reframe: true` and a reason. In this case
`reports` may be empty. Cited reports explain the change of judgment only.
The original user goal, permissions and formal acceptance criteria still
apply. Resolve outstanding work explicitly. The completion path follows
the reports cited by `mission_finish` for each criterion and their actual
dependencies. When a client fills every field of the native `task_advance`
tool, send `stop: null` to publish tasks or `tasks: null` to close a branch.
Two simultaneous actions are rejected before dispatch.

## Compaction and request budgets

`[runtime].task_selection` controls Chat's extra model request to select history.
It defaults to true. Set it to false for local continuation with the
current input, applicable history, constraints and ordinary budget checks.
The context window and compaction policy are independent. Apply a change
with the workbench Context switch or `/model reload` at a normal input
boundary. Running PTYs retain their handles.

Command Map ignores the Chat switch. The commander may set
`task_selection: true` on an individual task in `task_launch` or
`task_advance`, or on a single ordinary `worker.send` to a child. Each new
instruction defaults to local context. The choice preserves the Session and
its running processes.

### Experimental compaction modes

The primary capability mapping's `compaction_mode` applies to both manual and automatic handoffs.

| Mode | Supported service | Handoff |
| --- | --- | --- |
| `structured` (default) | Existing configurations | The original JSON summary with verified source references |
| `text` | Chat Completions or Responses | A plain-text handoff from the same model, with original inputs for unfinished work and verifiable source references retained |
| `provider` | Responses with explicit trigger support | The complete opaque item, stored in the project and replayed on later requests |

`provider` appends a final `compaction_trigger` to a tool-free `/responses` input.
The service must return one valid `compaction` item with nonempty `encrypted_content`.
The separate `/responses/compact` endpoint returns a replacement window and is outside this experiment.
A normal answer, a missing item or conflicting items leave the prior context active.
The failure is visible and the runtime does not silently switch modes.
Replay requires the original endpoint, model and account. API-key users need the original key.
Ordinary assistant text from a trigger does not cause a second request to shorten the reply.
A local checkpoint read, write or integrity failure stops the current session process.
Test in a separate project and keep the source history and project Blobs together.
Older binaries cannot reopen Sessions that contain the experimental formats.

For token-dense records, actual provider counts can exceed local estimates.
Setting `compaction_input_bps = 4200` under `[runtime.context_budget]` caps the
estimated input per handoff at 42% of the declared window. Ordinary requests,
tools and model output limits stay unchanged. Splitting costs additional requests
and tokens. In `provider` mode intermediate nodes use text, and only the root
requests an opaque item. Summaries are lossy. Recheck critical facts after resume.

### Triggers and usage

Automatic compaction defaults to on and uses additional model requests.
Set `auto_compact = false` under `[runtime]` to disable pressure-triggered
handoffs. Manual `/compact` remains available. If you separately enable
RSI, adopting an accepted change still requires its own handoff.
History selection has its own switch. After
a complete durable tool batch or completed Turn, fresh current context and
accepted continuation determine pressure. Defaults are 80% of B for evaluation
and a 50% soft target; required inputs, images and the latest complete tool batch
take priority over that target. A useful reduction that fits the hard budget can
still be adopted. A fitting source uses one handoff; larger sources use a finite
preplanned segment/merge graph. Every physical attempt, including segments,
merges, transport retries and size regeneration, shares the task's original request budget.
An isolated summary exceeding its UTF-8 byte limit may regenerate once using the
same frozen request. Transport and size attempts together stay capped at three
per node. Repeated oversize reports actual and maximum bytes; exhausted admissions
report the request-limit error. Neither clips JSON nor replays tools.
Only a complete validated root permits durable replacement. Invalid, persistently oversized,
cancelled or failed handoffs visibly defer replacement and retain the original
context and provider continuation. Summaries remain lossy, derived material;
offline fixtures do not establish real-task quality gains.
Machine protection references remain in durable facts and the provenance sidecar;
exact unfinished inputs reach the model as separate context. Provenance, narrative
and the Research spine remain validated without inventing completion.
On Resume after append-only Research updates, references refresh offline while
the previous derived handoff is retained; this refresh sends no model request.

A failed automatic compaction sample suppresses further
automatic sampling that Turn, but local capacity evaluation continues.

An active Turn reserves one admission for the next primary request, including
when a handoff needs several segments or a retry. New summaries ask for the
original goal, permissions, acceptance criteria, evidence and unresolved
questions. The model can choose another approach.

Tools in a batch share preview space. The allowance tightens at 60%, 75%,
85% and 95% of estimated input capacity. Process previews account for JSON
escaping. Raw captures keep their original limits and byte offsets.
When `read_output` is available directly or via `tool_search`, large file,
directory, search and MCP replies can include `truncated`, `preview` and
ordered `result_blobs`. Page each
blob with `read_output` using `next_offset`. Join the decoded bytes before
parsing JSON. A partial read still covers only what the tool returned.
Without readback the original result remains subject to the final input check.

The selector checks every task covered by a summary before adopting it.
An unrelated summary follows the existing bounded correction and local
continuation path. Missing or corrupted source data still fails verification.

Use `/context` to check the rejected input and its deficit. The fragment
budget already excludes tool definitions. The delivery estimate includes
retained continuation and overlaps the logical plan. Never add them together.
Image cost is unknown. Older records may lack these local estimates.
After a delivery-only rejection, a fresh request may fit after `/resume`.

After a recoverable stop, use `/resume` when prompted. If context recovery is
already active, inspect the local estimate with `/context` and use `/compact`
to summarize earlier work. Each handoff must fit the frozen snapshot in full.
The replacement budget accounts for the same recent tool results as a restart.
Send a new instruction when ready. The stopped task and tools are never replayed.

If fixed instructions, protected inputs and the latest tool batch still exceed
the input budget, use `/exit` and reopen with `chat --resume <session-id>`
and a configuration whose larger window is supported by the service. Corrupt
facts, missing outcomes and unknown execution effects remain integrity failures.

Optionally set `[runtime].compaction_reasoning_effort = "high"` for the isolated
compaction request. Omit it to inherit the primary setting. Compaction uses the
same model, endpoint and credentials; primary and vision requests are unchanged.
The server must support the selected effort; a refusal is shown without downgrade.

Optionally set `[runtime].task_selection_reasoning_effort = "low"` for isolated
task-context selection using the same primary model. Omission inherits primary;
main-task and compaction effort remain unchanged. The service must support the
selected value. Completed selector responses retain reported usage even when
their decisions fail validation; absent usage stays unknown.

## Model retries

Connection failures and transport interruptions before a complete model response receive
at most two retries, after 500ms and 1000ms. `/stop` and Ctrl+C can cancel the wait.
Each attempt consumes the existing request budget and records a separate request audit.
The request content, credentials, and continuation state stay fixed; each retry generates
the current response again from the start. Displayed fragments from an abandoned response
are explicitly marked as discarded. Only a complete successful sample enters history or
dispatches tools, and completed tools are never replayed. HTTP refusals, protocol errors,
and credential errors are not retried. After exhaustion, the checkpoint is retained;
follow the stop message to use `/resume` and enter a new task. RSI diagnosis and contrast
samples share that same budget; retry does not reopen an arm, replay a completed probe
command, or adopt a failed candidate.
Opted-in improvement also checks fresh friction at most once per16 settled durable
tool batches, with no active jobs, pending images, cancellation or unknown execution.
Its bounded source package prioritizes the latest eight signals. Accepted local
gains can apply in the same Turn after a successful tool-free handoff, complete-batch
preflight and durable definition checkpoint; task, budget and tool activations remain.
One improvement attempt has diagnosis, old, and new samples; same-Turn application
also needs a handoff sample. Each may make up to three physical attempts, for at most12 actual requests;
the original shared Turn budget can stop the attempt earlier.
New RSI sessions with multiple request audits for one scope must be resumed with
this version; older persona binaries reject those sessions.
Malformed Tool JSON is rejected before the whole sample dispatches. At most two
regenerations are allowed per consecutive rejection chain; only a fully accepted,
durably committed sample resets it. Cancellation/transport failure does not reset
the chain and completed tools are never replayed.

## Exports and diagnostics

`session list` and `session export` restore the durable Session state without
reconstructing every historical request. Use `session show SESSION_ID` for
the full historical request and source verification; it can take longer.

Export a session while preserving references to its process and materials:

```sh
# Replace SESSION_ID with an actual ID from session list.
"$ECHIDNA_BIN" session export SESSION_ID --format markdown --output session.md
```

Terminal replies start with **`Echidna>`**. `NO_COLOR=1` disables theme colors.
Piped output does not add the branded welcome or theme ANSI sequences. All builds
support explicit `chat --debug` to inspect actual request content and failure details.
Ordinary runs do not emit additional debug content.

All builds support explicit snapshots of failed requests without content redaction:

```sh
"$ECHIDNA_BIN" --config "$HOME/.config/echidna/provider.toml" chat --debug-failures ../debug-failures
```

The directory is relative to chat's actual working directory.
The feature is off by default. Successful and cancelled attempts save
nothing; each failed physical attempt gets a separate file, including failures before
a successful retry. Each file is created separately without overwriting.
The terminal reports save success or failure while preserving the original request
error and retry behavior. Snapshots retain the complete encoded request body,
endpoint and failure details without replacing fields, account values, opaque
content, image data or URL parameters. These are local diagnostics, not TLS
packet captures, RequestAudit or automatic replay inputs. Authentication headers
are not additionally stored. Returned text, reasoning summaries, Tool arguments
and server failure details are not masked or hidden as sensitive content.

## Long-context capacity

The explicit capability mapping's `context_window` determines local capacity;
model IDs do not imply capabilities. By default, output and tool-loop reserves
each use 12.5% of the declared window W. A larger explicit output requirement
increases the output reserve. The remaining input allowance B must also fit
instructions, tool schemas, history and provider continuation.

| Declared W | Usable input B | Pressure / soft target | Narrative allowance (bytes) |
| --- | --- | --- | --- |
| 272000 | 204000 | 163200 / 102000 | 16320 |
| 1000000 | 750000 | 600000 / 375000 | 60000 |
| 4000000 | 3000000 | 2400000 / 1500000 | 240000 |

These use default ratios without a larger output requirement. They are local
estimates, not exact provider tokens or verified server capacities. The old
64K/32K thresholds and eight-step content multiplier no longer apply. Tool
previews, Core writes, narrative, state and readback use separate configurable
shares. Allowances do not prefill requests; a per-tool preview is not a combined
batch allowance. Core storage has a separately configurable 512KiB default cap.
Raw capture, MCP and transport bounds remain independent.

New v6 handoffs budget Narrative JSON separately from protected exact inputs,
images and source references. The complete model projection still passes the
hard input budget. Historical summary units remain unchanged. Smaller windows
do not rewrite saved facts or silently remove required context.
