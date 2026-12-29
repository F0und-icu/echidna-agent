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

[Session architecture](architecture-overview.svg) and [task context](task-context-flow.svg) are original illustrations. The earlier [cover](readme-banner-still.png) and capability diagrams for [desktop](capabilities.svg) and [mobile](capabilities-mobile.svg) remain available as source artwork. The diagrams describe ownership and data flow. Their animation timing has no relation to request latency.

To rebuild the original cover GIF and still frame, install Chromium and ffmpeg. In the Web checkout, run `npm ci` once to install the renderer’s dependencies, including `playwright-core`.

```sh
cd /path/to/echidna-web
npm ci
node docs/readme/render.mjs --chrome /path/to/chrome \
  --source /path/to/echidna-agent/assets/readme-banner.svg
```
