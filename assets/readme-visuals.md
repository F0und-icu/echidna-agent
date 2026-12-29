# README visuals

[简体中文](../README.md) · [English](../README.en.md) · [Web screenshots](https://github.com/F0und-icu/echidna-web/blob/main/docs/readme/README.md)

## Terminal captures

The [wide terminal](cli-receipt.png) and [narrow terminal](cli-receipt-mobile.png) show separate runs in temporary projects. The CLI and Python ran locally. A scripted Responses service asked the `sdk-review` agent to run `python3 verify.py` once. The example compares two small functions with different input units. It measures neither a commercial SDK nor a model’s ability to diagnose a regression.

At the shell prompt, we ran the same script for comparison and queried the earlier agent call using `session commands`. The receipt belongs to the agent call. The wide capture also shows the original conversation reopening. Native PTY output was rendered with xterm.js in Chromium at 104 and 52 columns. Session IDs and timestamps vary between runs.

### Try the calculation

In a fresh directory, save `{"timeout":5}` in `setting.json` and the following code in `verify.py`.

```python
import json
value = json.load(open("setting.json"))["timeout"]
def legacy(seconds): return seconds * 1000
def current(milliseconds): return milliseconds
print("SDK 1:", legacy(value), "ms")
print("SDK 2:", current(value), "ms")
print("SDK 2 after migration:", current(value * 1000), "ms")
assert legacy(value) == current(value * 1000) == 5000
```

Running `python3 verify.py` prints `5000 ms`, `5 ms` and `5000 ms`. To inspect a receipt, use a session in which the agent actually ran a command. In the project root, use `echidna session list` and set `session` to the desired ID. The example below filters one row using optional `jq`. Omit the pipe and filter to view all rows.

```sh
echidna session commands "$session" --json |
  jq '.rows[0] | {call_id, call_end, direct_process, exit_code, capture, receipt_state}'
```

## Architecture and artwork

The cover pairs Echidna’s flowing E and four-wing butterfly with the four parts of a session. The command diagram follows one tool request through both checkpoints. The moving dots show order and direction. They carry no timing data.

| Artwork | Desktop | Phone |
| --- | --- | --- |
| Cover | [SVG](readme-banner.svg) · [Still](readme-banner-still.png) · [GIF](readme-banner.gif) | [SVG](readme-banner-mobile.svg) · [Still](readme-banner-mobile-still.png) · [GIF](readme-banner-mobile.gif) |
| Features | [SVG](capabilities.svg) | [SVG](capabilities-mobile.svg) |
| Command flow | [SVG](session-flow.svg) · [Still](session-flow-still.png) · [GIF](session-flow.gif) | [SVG](session-flow-mobile.svg) · [Still](session-flow-mobile-still.png) · [GIF](session-flow-mobile.gif) |

Both README languages use the mobile layout at 680 CSS pixels and below. Readers who prefer reduced motion get a still frame at either width. The guides also include a [multi-session overview](architecture-overview.svg) and a [task context diagram](task-context-flow.svg).

### Rebuild the illustrations

Install Node.js 22.16+, npm, Chromium and ffmpeg. Use the [Web renderer](https://github.com/F0und-icu/echidna-web/blob/main/docs/readme/render.mjs) from a local Web checkout. The command below installs its dependencies, including `playwright-core`, and rebuilds both sizes from the SVGs. Each animation runs for eight seconds at twelve frames per second.

```sh
(
  set -e
  cd /path/to/echidna-web
  npm ci
  ART=/path/to/echidna-agent/assets
  for name in readme-banner readme-banner-mobile session-flow session-flow-mobile
  do
    node docs/readme/render.mjs --chrome /path/to/chrome \
      --source "$ART/$name.svg"
  done
)
```
