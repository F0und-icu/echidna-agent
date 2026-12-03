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

```sh
"$HOME/.local/bin/echidna-web" --project /path/to/project --config /path/to/provider.toml
```

### CLI only: v0.0.3 Release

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
requests. The example configuration uses standard HTTP/SSE + Responses. See the
[setup guide](guides/setup.en.md) for other profiles and source-build steps.

```sh
ECHIDNA_BIN="$HOME/.local/bin/echidna"
"$ECHIDNA_BIN" init
"$ECHIDNA_BIN" --config /path/to/provider.toml doctor
"$ECHIDNA_BIN" --config /path/to/provider.toml chat
```

## System map

Run one Native Session from the CLI, or use optional Web coordination outside the
Harness to manage a shared task graph and separate child Sessions. Provider
configuration can be shared; each Session keeps its own Agent binding, context
and history.

[![Echidna architecture: optional Web coordination connects separate Native Sessions, each with one AgentLoop.](assets/architecture-overview.svg)](assets/architecture-overview.svg)

## Task context

Continue, switch or return to work in the same Chat. Echidna retrieves local
history candidates, uses bounded model selection and correction, then compiles
the current context. Complete history remains in the Session.

[![Automatic task context: local retrieval, bounded selection and correction, context compilation and complete Session history.](assets/task-context-flow.svg)](assets/task-context-flow.svg)

## Guides

[Setup and integrations](guides/setup.en.md) · [Agent definitions](guides/agents.en.md) ·
[Task context](guides/task-context.en.md) · [Everyday use](guides/runtime.en.md) ·
[Architecture and development](guides/architecture.en.md) ·
[Configuration templates](examples/README.md) · [Changelog](CHANGELOG.md)
