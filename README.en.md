<p>
  <a href="assets/readme-banner-still.png"><picture>
    <source media="(prefers-reduced-motion: reduce) and (max-width: 680px)" srcset="assets/readme-banner-mobile-still.png">
    <source media="(prefers-reduced-motion: reduce)" srcset="assets/readme-banner-still.png">
    <source media="(max-width: 680px)" srcset="assets/readme-banner-mobile.gif">
    <img src="assets/readme-banner.gif" width="100%" alt="Echidna Agent · A local Rust runtime. A butterfly orbits the context, model, tools and checkpoint of one session.">
  </picture></a>
</p>

<p align="center"><strong>Run a local agent. Inspect its work.</strong></p>

<p align="center">
  <a href="README.md">中文</a> ·
  <a href="#quick-start">Start</a> ·
  <a href="#command-receipts-and-terminals">Receipts</a> ·
  <a href="#system-map">Flow</a> ·
  <a href="#guides">Guides</a>
</p>

## Quick start

**Echidna Agent** is a local runtime written in Rust. Write instructions in Markdown and choose models and tools in TOML. Run the CLI on its own or connect it to [Echidna Web](https://github.com/F0und-icu/echidna-web).

To build from source, install Git, rustup and your system’s build tools. The repository pins Rust 1.93.1.

```sh
git clone https://github.com/F0und-icu/echidna-agent.git
cd echidna-agent
cargo build --locked --release
export PATH="$PWD/target/release:$PATH"
echidna --version
```

<details>
<summary><strong>Try the CLI and Web together</strong>　Run a local demo without a model account</summary>

On macOS or Linux, install curl, Bash, Git, Rust with rustup, a C toolchain, Node.js 22.16+ and npm. The installer builds both projects from `main` and needs network access the first time.

```sh
curl -fsSL \
  https://raw.githubusercontent.com/F0und-icu/echidna-web/main/scripts/install.sh \
  -o install-echidna.sh
bash install-echidna.sh
"$HOME/.local/bin/echidna-web" --demo
```

Open [127.0.0.1:8765](http://127.0.0.1:8765). The CLI reads notes in a temporary project. A local script supplies the model replies. Press `Ctrl+C` to exit and remove the demo.

If you used the installer, skip the source build. Run `export PATH="$HOME/.local/bin:$PATH"` and download a [configuration template](examples/README.md). [Installation paths, updates and version pinning](https://github.com/F0und-icu/echidna-web/blob/main/docs/guide.md#installation)

</details>

<details>
<summary><strong>Connect a model</strong>　API key · Codex · ChatGPT</summary>

From the source checkout, copy the text model template outside the repository. If you already have a configuration or downloaded a template separately, skip the copy and set `CONFIG` to the file’s absolute path. This keeps `--config` working when you change directories.

```sh
CONFIG="$HOME/.config/echidna/provider.toml"
mkdir -p "$HOME/.config/echidna"
cp -n examples/provider.toml "$CONFIG"
chmod 600 "$CONFIG"
```

Edit `"$CONFIG"` to set `base_url`, `model` and the capabilities your service supports. Follow the [key setup instructions](guides/setup.en.md#environment-variables-and-keys) to export `CYBER_AGENT_PRIMARY_API_KEY` in this shell. For a subscription, use the template and sign-in steps for [Codex](guides/setup.en.md#codex-compatible-subscription-sign-in) or [ChatGPT](guides/setup.en.md#chatgpt-subscription-sign-in).

```sh
echidna --config "$CONFIG" doctor
```

A `"status": "ready"` result means the local configuration passed validation. `doctor` does not read environment keys, call the model or connect to MCP servers. Check the service response when you submit your first task.

</details>

<p>
  <a href="assets/capabilities.svg"><picture>
    <source media="(max-width: 680px)" srcset="assets/capabilities-mobile.svg">
    <img src="assets/capabilities.svg" width="100%" alt="Agent definitions, task context, command receipts and terminals that belong to a session.">
  </picture></a>
</p>

<a id="first-task"></a>

## 01 / Write a migration note

One version of a sample SDK treats `timeout = 5` as seconds. The next treats it as milliseconds. Start with two lines of documentation and ask the agent to write an upgrade note.

<details>
<summary><strong>Try it in a temporary project</strong>　Set up the agent, start a chat and resume it</summary>

Set `CONFIG` as described under “Connect a model” above. Run these commands in the same shell. `init` creates project records, `agent init` copies the technical writing template and `agent check` validates its files, tools and static context budget locally.

```sh
PROJECT=$(mktemp -d)
cd "$PROJECT"
echidna init
printf '%s\n' 'SDK 1: timeout is in seconds.' \
  'SDK 2: timeout is in milliseconds.' > notes.txt
echidna agent init ./my-agent --id my-writer \
  --from technical-writing
echidna --config "$CONFIG" agent check ./my-agent
echidna --config "$CONFIG" chat --agent ./my-agent
```

Enter the task below at the `you>` prompt. This step uses your configured model. When it finishes, enter `/exit` to return to the shell. From the same project, reopen the latest session.

```sh
echidna session list
echidna --config "$CONFIG" chat --resume latest
```

Your shell keeps the temporary path in `$PROJECT`. For ongoing work, run `init` once in your project root. New projects store records under `.echidna/`. Tools run with your operating system permissions. The runtime has no built-in sandbox or per-command approval prompt. A remote provider receives the content selected for each request.

</details>

> Read notes.txt and write a short upgrade note for maintainers. The previous timeout was five seconds. Give the new value with its unit and say what still needs testing.

**Five seconds equals 5000 milliseconds.** The notes support the conversion. To check how the SDK actually handles that input, run each version and compare the results.

<a id="command-receipts-and-terminals"></a>

## 02 / Receipts and terminals

In a session with command tools, two small Python functions illustrate the unit change. The terminal starts with a manual check. The next command retrieves **the saved receipt for the agent’s earlier run**. Each execution has its own result.

<p>
  <a href="assets/cli-receipt.png"><picture>
    <source media="(max-width: 680px)" srcset="assets/cli-receipt-mobile.png">
    <img src="assets/cli-receipt.png" width="100%" alt="A shell check of timeout units followed by the saved receipt for an earlier agent command. The direct process exited with code zero and output capture was complete.">
  </picture></a>
</p>

<p align="right"><sub>Local CLI capture · <a href="assets/readme-visuals.md">Script and sources</a> · <a href="https://github.com/F0und-icu/echidna-web#command-map">Follow the investigation in Web ↗</a></sub></p>

**Look up a receipt.** In `echidna session list`, choose a session that used `run_command` or `run_commands`. Replace `SESSION_ID` below with its ID. Reading notes with the writing template above does not produce a shell receipt.

```sh
echidna session commands SESSION_ID
echidna session commands SESSION_ID --json
```

<details>
<summary>How can a command exit with code 0 and still have incomplete output?</summary>

| Question | Fields to inspect |
| --- | --- |
| How did the call end? Was the result saved? | `call_end` and `receipt_state` record these independently. |
| How did the direct process exit? | Check `direct_process`, `exit_code` and `signal`. A signal can leave the numeric code empty. Missing evidence stays unknown. |
| Did we capture all the output? | `capture` describes the recorded output. A process can exit with `0` and still have truncated output. `preview_truncated` applies only to the preview. |
| Which run does this describe? | `call_id`, `child_index` and `evidence_ref` identify the source. `observed_at` keeps the original observation time. |

Batches list members in their original order. Stopping a turn interrupts the commands the executor holds directly. File changes persist, and background processes need separate checks. Reading history or resuming a session never replays old commands. [Receipt fields and interruption](guides/runtime.en.md#inspect-command-receipts)

</details>

**Keep debugging.** The agent can use `list_ptys` to find an interpreter or debugger still running in this session and continue with its existing handle. On Unix, a script launched with `script_terminal` can request one companion terminal. [Web shows both panes](https://github.com/F0und-icu/echidna-web#terminal) read-only. Switching views leaves the processes running. Once the runtime exits, `/resume` cannot restore process memory. [Interactive programs and linked terminals](guides/runtime.en.md#continue-an-interactive-program-in-the-same-session)

<a id="system-map"></a>

## 03 / Follow a tool call

Each session binds one agent definition and runs one AgentLoop. When the model requests a tool, the runtime saves the reply before executing the command. It then saves the result with its matching call before the next model request.

<p>
  <a href="assets/session-flow-still.png"><picture>
    <source media="(prefers-reduced-motion: reduce) and (max-width: 680px)" srcset="assets/session-flow-mobile-still.png">
    <source media="(prefers-reduced-motion: reduce)" srcset="assets/session-flow-still.png">
    <source media="(max-width: 680px)" srcset="assets/session-flow-mobile.gif">
    <img src="assets/session-flow.gif" width="100%" alt="The model receives context. The runtime checkpoints the reply, runs a command and checkpoints the paired result before the next step.">
  </picture></a>
</p>

<p align="right"><sub>Execution order · <a href="assets/session-flow-still.png">Still frame</a> · <a href="assets/architecture-overview.svg">Multiple sessions</a> · <a href="guides/architecture.en.md">Architecture guide ↗</a></sub></p>

<a id="task-context"></a>

### Switch tasks in one conversation

A single conversation can move from a migration note to test coverage and back to the original draft. Echidna keeps the session history and selects material for each input.

- **Return to earlier work.** By default, local retrieval finds candidates and a separate request to the primary model identifies relevant history. Set `task_selection = false` under `[runtime]` to skip the extra request. Web saves its **Context** setting per chat.
- **Check available space.** Use `/context` to compare current estimates with the last successful plan and a rejected input. Automatic handoffs at high pressure use model quota. Set `auto_compact = false` to turn off this trigger. Manual `/compact` stays available.
- **Recover after a stop.** When a turn stops in a recoverable state, use `/resume` inside Chat to rebuild the model session. After leaving the CLI, use `chat --resume latest` or specify a session ID.

[How context is selected](guides/task-context.en.md) · [Compaction and budgets](guides/runtime.en.md#compaction-and-request-budgets) · [Session exports](guides/runtime.en.md#exports-and-diagnostics)

<details>
<summary>Coordinate multiple sessions in Command Map</summary>

[Echidna Web](https://github.com/F0und-icu/echidna-web) coordinates the task graph outside the runtime. In **Command Map**, the commander can use `model_preflight`, `model_recommend` and `model_apply` to check and configure a worker’s model. A successful readback confirms the configuration. Workers claim tasks atomically with `task_claim` and submit evidence with `report_submit`. After review, the commander can schedule follow-up work or pursue a new explanation with `task_advance`. To finish, `mission_finish` links each acceptance criterion to accepted reports.

Tasks in a mission share a knowledge graph. The commander can reuse findings, supply original evidence alone, ask for an independent assessment or compare competing claims. Reusing material across missions requires explicit selection of reviewed sources. A new approach keeps the user’s goals, permissions and acceptance criteria. [Project knowledge and replanning](guides/runtime.en.md#using-project-knowledge-and-revisiting-a-plan)

</details>

<a id="models-and-tools"></a>

## 04 / Models and tools

**[Define an agent](guides/agents.en.md)** by editing `persona.md`, `work.md` and `methods/`. Set tools and memory scope in `agent.toml`. The built-in research agent is the default when no external definition is selected.

**[Connect a provider](guides/setup.en.md#2-configure-a-model)** using Responses or streaming Chat Completions with an API key. Declare supported inputs, tool calling and context size.

**[Check model capabilities](guides/capabilities.md)** with `/capabilities` in Chat or `echidna --config "$CONFIG" capabilities` in the shell. The offline view separates configuration, catalog metadata and time-limited service observations. The linked guide is in Chinese.

**[Add MCP tools](guides/setup.en.md#manage-project-mcp-servers)** by asking the agent to register an HTTP or local stdio server, test it, reload it and list the tools. Use `session` for one conversation or `project` to share it within the project.

<details>
<summary><strong>Images and audio</strong>　Multimodal inputs, hosted generation and dedicated services</summary>

Queue files for the next turn with `/image PATH` and `/audio PATH`. Route images to a [multimodal primary](examples/provider-multimodal.toml) or a [separate vision model](examples/provider-text-vision.toml). Generation, editing, speech synthesis and transcription each require the corresponding provider capability.

For a Codex subscription, set `hosted_image_generation = true` in the primary capability mapping to use the hosted `gpt-image-2` tool under your plan limits. Editing an existing image also requires `image_input = true`. A dedicated image connection takes precedence.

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

## Guides

[Setup and sign-in](guides/setup.en.md) · [Agent definitions](guides/agents.en.md) · [Everyday use](guides/runtime.en.md) · [JSONL client example](guides/chat-events.md) · [Architecture and development](guides/architecture.en.md) · [Report an issue](https://github.com/F0und-icu/echidna-agent/issues)

<details>
<summary>Older CLI downloads and platform support</summary>

The [v0.0.3 archives](https://github.com/F0und-icu/echidna-agent/releases/tag/v0.0.3) contain the CLI from that release. Build from current source for the capability profiles, media records and agent terminals described here. Update the CLI and Web together. Older builds cannot resume sessions containing newer events.

[macOS arm64](https://github.com/F0und-icu/echidna-agent/releases/download/v0.0.3/echidna-0.0.3-aarch64-apple-darwin.tar.gz) · [Linux x86_64](https://github.com/F0und-icu/echidna-agent/releases/download/v0.0.3/echidna-0.0.3-x86_64-unknown-linux-gnu.tar.gz) · [Windows x86_64](https://github.com/F0und-icu/echidna-agent/releases/download/v0.0.3/echidna-0.0.3-x86_64-pc-windows-msvc.tar.gz) · [SHA256SUMS](https://github.com/F0und-icu/echidna-agent/releases/download/v0.0.3/SHA256SUMS)

Linux archives were built on Ubuntu 24.04. Compatibility with older distributions is unverified. The Windows release lacks subscription credential storage, stdio MCP, session deletion, RSI script publication and directory entry syncing. Durability after a sudden shutdown remains unverified. The workbench installer supports macOS and Linux.

</details>

---

<p align="center"><sub><a href="#quick-start">Top ↑</a> · <a href="assets/readme-banner-still.png">Still cover</a> · <a href="assets/readme-visuals.md">Visuals</a> · <a href="CHANGELOG.md">Changelog</a></sub></p>
