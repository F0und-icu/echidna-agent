<p align="center">
  <a href="assets/readme-banner-still.png"><picture>
    <source media="(prefers-reduced-motion: reduce)" srcset="assets/readme-banner-still.png">
    <img src="assets/readme-banner.gif" alt="Echidna — a configurable local Agent Harness. Shape the work. Keep the trail." width="100%">
  </picture></a>
</p>

<p align="right"><sub>Original workflow illustration · <a href="assets/readme-banner-still.png">Static cover</a> · <a href="assets/readme-visuals.md">Sources and rebuild</a></sub></p>

<p align="center"><a href="README.md">简体中文</a> · <strong>English</strong></p>

<p align="center">
  <a href="#quick-start">Quick start</a> ·
  <a href="#system-map">System map</a> ·
  <a href="#task-context">Task context</a> ·
  <a href="#command-receipts-and-terminals">Commands and terminals</a> ·
  <a href="CHANGELOG.md">Changelog</a> ·
  <a href="#guides">Guides</a>
</p>

---

Echidna is a Rust Agent Harness for individual use. Start with its built-in
vulnerability research definition or bind local files for persona, work and
methods—for technical writing and other tasks. The CLI runs on its own. An
optional Web workbench coordinates separate Sessions outside the Harness; every
Native Session has one AgentLoop.

<a href="assets/capabilities.svg"><picture>
  <source media="(max-width: 680px)" srcset="assets/capabilities-mobile.svg">
  <img src="assets/capabilities.svg" width="100%" alt="Capability atlas: editable Agents, tools, task context, resumable Sessions, image input and inspectable records.">
</picture></a>

Project files, tool execution and Session records stay local. If configured with
a remote model, selected request content is sent to that Provider. Tools run with
your user permissions; the Harness has no built-in sandbox or execution approval layer.

| Goal | Start here |
| --- | --- |
| Choose a model for images or long documents | Compare configured capabilities, recent service observations and verified results in [project profiles](guides/capabilities.md) (Chinese). |
| Investigate a problem across Sessions | Give [Command Map](#system-map) a goal and acceptance criteria. The commander can change direction as evidence comes in. |
| Check the outcome of a command or return to an interpreter | Use [command receipts and terminals](#command-receipts-and-terminals) to distinguish past results from live processes. |

## Quick start

### Full workbench (CLI + Web)

Run the unified source installer on macOS or Linux. It builds and installs
`echidna` and `echidna-web` from public sources. The first install requires curl,
Bash, Git, Rust/rustup, a C toolchain, Node.js 22.16+ and npm. The installer does
not add system prerequisites. Use Command Line Tools on macOS and your
distribution's build tools on Linux.

```sh
curl -fsSL https://raw.githubusercontent.com/F0und-icu/echidna-web/main/scripts/install.sh -o install-echidna.sh && bash install-echidna.sh
```

By default, files go to `~/.local/share/echidna-workbench` (respecting
`XDG_DATA_HOME`) and commands to `~/.local/bin`. Rerun the installer to update
both components. See the [Web install guide](https://github.com/F0und-icu/echidna-web/blob/main/docs/guide.md#installation)
for version and directory options.

**Offline demo**

```sh
"$HOME/.local/bin/echidna-web" --demo
```

Then open [the local workbench](http://127.0.0.1:8765).

**Connect a project**

For a new project, run `"$HOME/.local/bin/echidna" init` once in its root.
For an existing project, use its original directory and configuration.

```sh
"$HOME/.local/bin/echidna-web" --project /path/to/project --config /path/to/provider.toml
```

### CLI only: v0.0.3 Release

The downloads below are older CLI builds. Build both repositories from
`main` for capability profiles, Agent terminals and the current Command Map.
Sessions written by a newer CLI may require that version to resume.

Download from the [latest Release](https://github.com/F0und-icu/echidna-agent/releases/latest).
Check [SHA256SUMS](https://github.com/F0und-icu/echidna-agent/releases/download/v0.0.3/SHA256SUMS)
before extracting an archive.

| Platform | Architecture | CLI archive |
| --- | --- | --- |
| macOS | arm64 | [Download](https://github.com/F0und-icu/echidna-agent/releases/download/v0.0.3/echidna-0.0.3-aarch64-apple-darwin.tar.gz) |
| Linux | x86_64 (glibc) | [Download](https://github.com/F0und-icu/echidna-agent/releases/download/v0.0.3/echidna-0.0.3-x86_64-unknown-linux-gnu.tar.gz) |
| Windows | x86_64 | [Download](https://github.com/F0und-icu/echidna-agent/releases/download/v0.0.3/echidna-0.0.3-x86_64-pc-windows-msvc.tar.gz) |

Archives contain only the CLI. Windows does not support subscription credential
storage, stdio MCP, Session deletion or RSI script publication. Directory entry
syncing is unavailable, so durability after an abrupt shutdown is unverified.
The Web installer also does not support Windows. Linux is built on Ubuntu 24.04;
older system compatibility is unverified. Platform startup smokes do not establish
full feature coverage.

After configuring a Provider, point `ECHIDNA_BIN` to the CLI—for example, the
default workbench install at `~/.local/bin/echidna` or an extracted Release binary.
`doctor` checks local configuration only; submitting a Chat input starts model
requests. The example uses Responses. API-key connections can select streaming
Chat Completions with `wire_api = "chat_completions"`. See the
[setup guide](guides/setup.en.md) for other profiles and source-build steps.

```sh
ECHIDNA_BIN="$HOME/.local/bin/echidna"
"$ECHIDNA_BIN" init
"$ECHIDNA_BIN" --config /path/to/provider.toml doctor
"$ECHIDNA_BIN" --config /path/to/provider.toml chat
```

## Images and audio

This source version accepts local files through `/image <path>` and `/audio <path>`
in Chat. Explicitly configured Providers can also generate and edit images,
synthesize speech, and transcribe audio. The Web workbench displays durable images
and audio, which remain available when a Session is reopened.

For a [Codex subscription](guides/setup.en.md#codex-compatible-subscription-sign-in),
set `hosted_image_generation = true` in the primary connection's capability mapping.
Ask for an image in Chat. The built-in tools use `gpt-image-2` and Codex plan limits
without an extra API key or a `hosted_image_model` override. Declare `image_input = true`
to edit existing images. A dedicated image connection takes precedence.

Media capabilities are not inferred from model names. Add only the selections you
need to an existing configuration. Define each mapping's complete fields first
using the [configuration templates](examples/README.md), and declare only capabilities
the selected model actually supports:

```toml
[agent_profiles.default.media]
hosted_image_model = "your-hosted-image-model"  # primary mapping: hosted_image_generation = true
hosted_image_quality = "low"                    # optional: auto, low, medium, high
image_provider = "primary"
image_model = "your-image-model"
image_capability_mapping = "image-mapping"      # image_generation and/or image_edit
speech_provider = "primary"
speech_model = "your-speech-model"
speech_capability_mapping = "speech-mapping"    # speech_generation = true
transcription_provider = "primary"
transcription_model = "your-transcription-model"
transcription_capability_mapping = "audio-mapping" # audio_transcription = true
```

Dedicated image, speech and transcription endpoints use the selected Provider's
API key; subscription access does not automatically enable those endpoints.
Models, formats and access depend on the service. Dedicated image output supports
PNG/JPEG; speech supports MP3, WAV, Opus, AAC and FLAC. Request records show
usage actually returned by the service; absent usage is not reported as zero.
Generated images are limited to 32 MiB each, local audio inputs to 25 MiB, and
audio content must match its filename extension.
These capabilities describe this source version and are not in the published
v0.0.3 binaries.
Older binaries cannot read the new media events and must not resume Sessions
that contain them.

## System map

Run one Native Session from the CLI, or use optional Web coordination outside the
Harness to manage a shared task graph and separate child Sessions. Provider
configuration can be shared; each Session keeps its own Agent binding, context
and history.

For a month-end discrepancy, one Session can check the totals independently
while another builds a reconciliation tool. If removing duplicates leaves a
gap, the commander can investigate refunds using accepted findings or ask a
fresh Session to start from the original exports. The user's goal, permissions
and acceptance criteria still apply when the plan changes.

| Stage | Native Command Map tools |
| --- | --- |
| Model choice | The commander can check and compare routes with `model_preflight` and `model_recommend`, then use `model_apply` to configure a worker and read back its active settings. |
| Dispatch | The commander calls `worker_create` and `task_launch`. A child calls `task_claim` with no arguments to claim its assignment atomically. |
| Review | Children submit checks and evidence with `report_submit`. The commander uses `report_review` to accept or return a report and `task_advance` to continue, change direction or close a branch. |
| Completion | The commander maps each criterion to accepted reports with `mission_finish`. A matching, successful standalone report or finish ends the turn once the result is durable. |

Web exposes these tools to the appropriate roles through its local coordinator.
In ordinary Chat, `/capabilities` shows local observations, declarations and
unknowns offline. Model selection can query a catalog. Actual inference and
task outcomes require separate evidence.

[![Echidna architecture: optional Web coordination connects separate Native Sessions, each with one AgentLoop.](assets/architecture-overview.svg)](assets/architecture-overview.svg)

## Task context

**Context** beside the Chat composer controls the extra model request for
history selection. It defaults to on. With it off, local selection keeps the
current input, relevant history and constraints. In the CLI, set
`task_selection` under `[runtime]`.

Command Map uses task links by default. The commander can enable
`task_selection` for one instruction and separately choose shared context,
original evidence only, an independent assessment or a synthesis. Each
Mission keeps its own questions and conclusions. Reuse across Missions
requires explicit references to reviewed project material. See
[project knowledge and changes of plan](guides/runtime.en.md#using-project-knowledge-and-revisiting-a-plan).

[![Automatic task context: local retrieval, bounded selection and correction, context compilation and complete Session history.](assets/task-context-flow.svg)](assets/task-context-flow.svg)

## Command receipts and terminals

Run `echidna session commands SESSION_ID --json` in the project to check
how a call ended, what happened to its direct process, whether output was
truncated and when it was observed. Batches show one row per member.
Missing results remain unknown.

To continue a debugger or interpreter across turns, the Agent can call
`list_ptys` in the Session that owns the process. On Unix a script launched
with `script_terminal` can request one companion terminal. Web shows only
the selected Session's terminals. Changing tabs leaves the program running.
After its runtime exits, history and `/resume` cannot recover process memory.
See [interactive programs](guides/runtime.en.md#continue-an-interactive-program-in-the-same-session).

## Guides

[Setup and integrations](guides/setup.en.md) · [Agent definitions](guides/agents.en.md) ·
[Task context](guides/task-context.en.md) · [Everyday use](guides/runtime.en.md) ·
[Architecture and development](guides/architecture.en.md) ·
[Configuration templates](examples/README.md) · [Changelog](CHANGELOG.md)
