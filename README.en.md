# Echidna Agent

[简体中文](README.md) · [Quick start](#quick-start) · [Guides](#guides) · [Changelog](CHANGELOG.md)

Echidna is a local agent runtime written in Rust. Ask an agent to read a project, run a check or keep a debugger open across turns. You can inspect what ran and pick up a saved conversation later. Markdown files describe how the agent works. TOML selects its models and tools. Use the CLI on its own or manage several sessions in [Echidna Web](https://github.com/F0und-icu/echidna-web).

<a href="assets/cli-receipt.png"><picture>
  <source media="(max-width: 680px)" srcset="assets/cli-receipt-mobile.png">
  <img src="assets/cli-receipt.png" width="100%" alt="A shell check of timeout units followed by the saved receipt for an earlier agent command. The direct process exited with code zero and output capture was complete.">
</picture></a>

A timeout of `5` meant seconds in one version of a sample SDK and milliseconds in the next. The terminal shows a manual check, followed by a lookup of the agent’s earlier run. Each has its own result. [How we captured the example](assets/readme-visuals.md) · [Follow the investigation in Web](https://github.com/F0und-icu/echidna-web#command-map)

## Quick start

### Choose an installation

**To explore without a model account**, install the CLI and Web together on macOS or Linux. The installer builds both repositories from `main`. You’ll need curl, Bash, Git, Rust with rustup, a C toolchain, Node.js 22.16+ and npm. The initial build needs network access.

```sh
curl -fsSL https://raw.githubusercontent.com/F0und-icu/echidna-web/main/scripts/install.sh -o install-echidna.sh
bash install-echidna.sh
"$HOME/.local/bin/echidna-web" --demo
```

Open [127.0.0.1:8765](http://127.0.0.1:8765). The CLI reads notes in a temporary project. A local test service supplies the model responses. Press `Ctrl+C` to exit and remove the demo. See [installation options](https://github.com/F0und-icu/echidna-web/blob/main/docs/guide.md#installation) for updates and version pinning.

**For the CLI alone**, install Git, rustup and your system’s build tools. The repository pins Rust 1.93.1. Run the following commands in the same shell.

```sh
git clone https://github.com/F0und-icu/echidna-agent.git
cd echidna-agent
cargo build --locked --release
export PATH="$PWD/target/release:$PATH"
echidna --version
```

If you installed the workbench, run `export PATH="$HOME/.local/bin:$PATH"` and download a [configuration template](examples/README.md) directly. You can skip the source build.

### Connect a model

From a source checkout, copy the text model template outside the repository. If you already have a configuration or downloaded a template separately, skip the copy and set `CONFIG` to its absolute path. This keeps `--config` working when you change directories.

```sh
CONFIG="$HOME/.config/echidna/provider.toml"
mkdir -p "$HOME/.config/echidna"
cp -n examples/provider.toml "$CONFIG"
chmod 600 "$CONFIG"
```

Edit `"$CONFIG"` to set `base_url`, `model` and the capabilities your service supports. Follow the [key setup instructions](guides/setup.en.md#environment-variables-and-keys) to export `CYBER_AGENT_PRIMARY_API_KEY` in this shell. For subscription access, use the template and sign-in steps for [Codex](guides/setup.en.md#codex-compatible-subscription-sign-in) or [ChatGPT](guides/setup.en.md#chatgpt-subscription-sign-in).

```sh
echidna --config "$CONFIG" doctor
```

A `"status": "ready"` result means the local configuration passed validation. `doctor` does not read environment keys, call the model or connect to MCP servers. Check the actual service response when you submit your first task.

### Write a migration note

Try this in a fresh directory. `init` creates the project records. `agent init` gives you a local copy of the technical writing template, and `agent check` validates its files, tools and static context budget offline.

```sh
PROJECT=$(mktemp -d)
cd "$PROJECT"
echidna init
printf '%s\n' 'SDK 1: timeout is in seconds.' 'SDK 2: timeout is in milliseconds.' > notes.txt
echidna agent init ./my-agent --id my-writer --from technical-writing
echidna --config "$CONFIG" agent check ./my-agent
echidna --config "$CONFIG" chat --agent ./my-agent
```

At the `you>` prompt, send the following task. This step uses your configured model.

> Read notes.txt and write a short upgrade note for maintainers. The previous timeout was five seconds. Give the new value with its unit and say what still needs testing.

Look for **5000 milliseconds**. The notes support the conversion. To verify an SDK’s behavior, you would also need to run that version.

Enter `/exit` to return to the shell. From the same project directory, list saved sessions and reopen the latest one.

```sh
echidna session list
echidna --config "$CONFIG" chat --resume latest
```

The temporary directory is available as `$PROJECT` in your current shell. For ongoing work, run `init` once in your own project root. New projects store records under `.echidna/`. Tools run with your operating system permissions. The runtime has no built-in sandbox or per-command approval prompt. When you use a remote model, your provider receives the content selected for each request.

## Command receipts and terminals

**Check a past command.** Choose a session that used `run_command` or `run_commands` and replace `SESSION_ID` with its ID from `echidna session list`. Reading a file with the writing template above does not create a shell receipt.

```sh
echidna session commands SESSION_ID
echidna session commands SESSION_ID --json
```

| Question | Fields to inspect |
| --- | --- |
| How did the call end? Was the result saved? | `call_end` and `receipt_state` record these independently. |
| How did the direct process exit? | Check `direct_process`, `exit_code` and `signal`. A signal can leave the numeric code empty. Missing evidence stays unknown. |
| Did we capture all the output? | `capture` describes the recorded output. A process can exit with `0` and still have truncated output. `preview_truncated` applies only to the preview. |
| Which run does this describe? | `call_id`, `child_index` and `evidence_ref` identify the source. `observed_at` keeps the original observation time. |

Batches list members in their original order. Stopping a turn interrupts the commands the executor holds directly. File changes persist, and background processes need separate checks. Reading history or resuming a session never replays old commands. [Receipt fields and interruption](guides/runtime.en.md#inspect-command-receipts)

**Continue a running program.** To keep an interpreter’s variables or a debugger’s breakpoints across turns, the agent can use `list_ptys` to find a terminal in the current session and continue with its existing handle. On Unix, a script launched with `script_terminal` can request one companion terminal. Web shows both panes read-only. Switching views leaves the processes alone. Once the runtime exits, `/resume` cannot restore process memory. [Interactive programs and linked terminals](guides/runtime.en.md#continue-an-interactive-program-in-the-same-session)

## Task context

A single conversation can move from a migration note to test coverage and back to the original draft. Echidna keeps the session history and selects material for each input.

- **Return to earlier work.** By default, local retrieval finds candidates and a separate request to the primary model identifies relevant history. Set `task_selection = false` under `[runtime]` to skip the extra request. Web saves its **Context** setting per chat.
- **Check available space.** Use `/context` for a local budget estimate. `/compact` asks the model to produce a handoff and uses model quota.
- **Recover after a stop.** When a turn stops in a recoverable state, use `/resume` inside Chat to rebuild the model session. After leaving the CLI, use `chat --resume latest` or specify a session ID.

[How context is selected](guides/task-context.en.md) · [Compaction and budgets](guides/runtime.en.md#compaction-and-request-budgets) · [Session exports](guides/runtime.en.md#exports-and-diagnostics)

## Models and tools

| Goal | Where to start |
| --- | --- |
| Change how an agent works | Edit `persona.md`, `work.md` and `methods/`. Set tools and memory scope in `agent.toml`. The built-in research agent is the default when no external definition is selected. [Agent definitions](guides/agents.en.md) |
| Connect a third-party model | API key connections support Responses and streaming Chat Completions. Declare supported inputs, tool calling and context size. [Provider setup](guides/setup.en.md#2-configure-a-model) |
| Check model fit | Enter `/capabilities` in Chat or run `echidna --config "$CONFIG" capabilities`. The offline view separates configuration, catalog metadata and time-limited service observations. [Capability profiles, in Chinese](guides/capabilities.md) |
| Add MCP tools | Ask the agent to register a server, test it, reload it and list the tools. Use `session` for one conversation or `project` to share it within the project. [HTTP and local stdio MCP](guides/setup.en.md#manage-project-mcp-servers) |

### Images and audio

Queue files for the next turn with `/image PATH` and `/audio PATH`. Route images to a [multimodal primary](examples/provider-multimodal.toml) or a [separate vision model](examples/provider-text-vision.toml). Generation, editing, speech synthesis and transcription each require the corresponding provider capability.

For a Codex subscription, set `hosted_image_generation = true` in the primary capability mapping to use the hosted `gpt-image-2` tool under your plan limits. Editing an existing image also requires `image_input = true`. A dedicated image connection takes precedence.

<details>
<summary>Configure dedicated media connections</summary>

Start with a [complete template](examples/README.md). Define your providers and capability mappings, then set only the operations you need. Dedicated endpoints use the selected provider’s API key. Replace the sample names with your own.

```toml
[agent_profiles.default.media]
image_provider = "primary"
image_model = "your-image-model"
image_capability_mapping = "image-mapping"
speech_provider = "primary"
speech_model = "your-speech-model"
speech_capability_mapping = "speech-mapping"
transcription_provider = "primary"
transcription_model = "your-transcription-model"
transcription_capability_mapping = "audio-mapping"
```

Declare `image_generation` or `image_edit`, `speech_generation` and `audio_transcription` in the corresponding mappings. API key connections that support hosted generation can set `hosted_image_model` and `hosted_image_quality`. Generated images are limited to 32 MiB each and local audio inputs to 25 MiB.

</details>

## System map

Each native session binds one agent definition and runs one AgentLoop. The session owns its model requests, tool calls, receipts and checkpoints. For work across sessions, [Echidna Web](https://github.com/F0und-icu/echidna-web) coordinates the task graph outside the runtime.

[![Web coordinates a commander and separate child sessions. Each native session keeps its own definition, context, tools and checkpoints.](assets/architecture-overview.svg)](assets/architecture-overview.svg)

In **Command Map**, the commander can use `model_preflight`, `model_recommend` and `model_apply` to check and configure a worker’s model. A successful readback confirms the configuration. Workers claim tasks atomically with `task_claim` and submit evidence with `report_submit`. After review, the commander can schedule follow-up work or pursue a new explanation with `task_advance`. To finish, `mission_finish` links each acceptance criterion to accepted reports.

Tasks in a mission share a knowledge graph. The commander can reuse findings, supply original evidence alone, ask for an independent assessment or compare competing claims. Reusing material across missions requires explicit selection of reviewed sources. A new approach keeps the user’s goals, permissions and acceptance criteria. [Project knowledge and replanning](guides/runtime.en.md#using-project-knowledge-and-revisiting-a-plan)

## Guides

[Setup and sign-in](guides/setup.en.md) · [Agent definitions](guides/agents.en.md) · [Everyday use](guides/runtime.en.md) · [JSONL client example](guides/chat-events.md) · [Architecture and development](guides/architecture.en.md) · [Report an issue](https://github.com/F0und-icu/echidna-agent/issues)

<details>
<summary>Older CLI downloads and platform support</summary>

The [v0.0.3 archives](https://github.com/F0und-icu/echidna-agent/releases/tag/v0.0.3) contain the CLI from that release. Build from current source for the capability profiles, media records and agent terminals described here. Update the CLI and Web together. Older builds cannot resume sessions containing newer events.

[macOS arm64](https://github.com/F0und-icu/echidna-agent/releases/download/v0.0.3/echidna-0.0.3-aarch64-apple-darwin.tar.gz) · [Linux x86_64](https://github.com/F0und-icu/echidna-agent/releases/download/v0.0.3/echidna-0.0.3-x86_64-unknown-linux-gnu.tar.gz) · [Windows x86_64](https://github.com/F0und-icu/echidna-agent/releases/download/v0.0.3/echidna-0.0.3-x86_64-pc-windows-msvc.tar.gz) · [SHA256SUMS](https://github.com/F0und-icu/echidna-agent/releases/download/v0.0.3/SHA256SUMS)

Linux archives were built on Ubuntu 24.04. Compatibility with older distributions is unverified. The Windows release lacks subscription credential storage, stdio MCP, session deletion, RSI script publication and directory entry syncing. Durability after a sudden shutdown remains unverified. The workbench installer supports macOS and Linux.

</details>
