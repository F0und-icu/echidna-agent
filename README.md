<p>
  <a href="assets/readme-banner-still.png"><picture>
    <source media="(prefers-reduced-motion: reduce) and (max-width: 680px)" srcset="assets/readme-banner-mobile-still.png">
    <source media="(prefers-reduced-motion: reduce)" srcset="assets/readme-banner-still.png">
    <source media="(max-width: 680px)" srcset="assets/readme-banner-mobile.gif">
    <img src="assets/readme-banner.gif" width="100%" alt="Echidna Agent · 本地 Rust 运行时。蝶翼周围的轨道连接上下文、模型、工具与检查点。">
  </picture></a>
</p>

<p align="center"><strong>在终端运行 Agent，随时查看执行记录。</strong></p>

<p align="center">
  <a href="README.en.md">English</a> ·
  <a href="#快速开始">快速开始</a> ·
  <a href="#命令回执与终端">回执</a> ·
  <a href="#系统图">系统图</a> ·
  <a href="#指南">指南</a>
</p>

## 快速开始

**Echidna Agent** 是 Rust 编写的本地运行时。用 Markdown 写工作方法，用 TOML 选模型和工具。可独立使用 CLI 或接入 [Echidna Web](https://github.com/F0und-icu/echidna-web)。

从源码构建需要 Git、rustup 和系统编译工具。仓库指定 Rust 1.93.1。

```sh
git clone https://github.com/F0und-icu/echidna-agent.git
cd echidna-agent
cargo build --locked --release
export PATH="$PWD/target/release:$PATH"
echidna --version
```

<details>
<summary><strong>免账号演示</strong>　安装 CLI 和 Web</summary>

在 macOS 或 Linux 上准备 curl、Bash、Git、Rust 和 rustup、C 编译工具、Node.js 22.16+ 及 npm。安装器从两个仓库的 `main` 构建，首次运行需要联网。

```sh
curl -fsSL \
  https://raw.githubusercontent.com/F0und-icu/echidna-web/main/scripts/install.sh \
  -o install-echidna.sh
bash install-echidna.sh
"$HOME/.local/bin/echidna-web" --demo
```

打开 [127.0.0.1:8765](http://127.0.0.1:8765)。CLI 会读取临时项目里的笔记，本机脚本提供模型回复。按 `Ctrl+C` 退出并清理演示。

已用安装器的用户可以跳过源码构建。执行 `export PATH="$HOME/.local/bin:$PATH"`，从[配置模板](examples/README.md)下载需要的 TOML。[安装目录、更新与版本固定](https://github.com/F0und-icu/echidna-web/blob/main/docs/guide.md#installation)

</details>

<details>
<summary><strong>连接模型</strong>　API Key · Codex · ChatGPT</summary>

从源码目录复制文本模型模板。已有配置或已单独下载模板时，跳过复制，将 `CONFIG` 设为该文件的绝对路径。这样切换到项目目录后仍可以使用同一份配置。

```sh
CONFIG="$HOME/.config/echidna/provider.toml"
mkdir -p "$HOME/.config/echidna"
cp -n examples/provider.toml "$CONFIG"
chmod 600 "$CONFIG"
```

编辑 `"$CONFIG"`，填写 `base_url`、`model` 和服务实际支持的能力。按[密钥说明](guides/setup.md#环境变量与密钥)在当前终端导出 `CYBER_AGENT_PRIMARY_API_KEY`。使用订阅时，改用 [Codex](guides/setup.md#codex-兼容订阅登录) 或 [ChatGPT](guides/setup.md#chatgpt-订阅登录) 的模板和登录步骤。

```sh
echidna --config "$CONFIG" doctor
```

看到 `"status": "ready"` 表示本地配置通过检查。`doctor` 不读取环境变量里的密钥，也不请求模型或 MCP 服务。首次提交任务时再核对服务响应。

</details>

<p>
  <a href="assets/capabilities.svg"><picture>
    <source media="(max-width: 680px)" srcset="assets/capabilities-mobile.svg">
    <img src="assets/capabilities.svg" width="100%" alt="用文件定义 Agent，按任务选择上下文，核对命令回执，保留会话终端。">
  </picture></a>
</p>

<a id="第一条任务"></a>

## 01 / 给维护者写一条升级提示

同一份配置里的 `timeout = 5`，旧版按秒解释，新版按毫秒解释。先让 Agent 读两行说明，写出迁移建议。

<details>
<summary><strong>临时项目试跑</strong>　初始化、对话和恢复命令</summary>

先按上面的“连接模型”设置 `CONFIG`，在同一个 Shell 中执行。`init` 创建项目记录，`agent init` 复制技术写作模板，`agent check` 在本地检查定义、工具和静态上下文预算。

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

把下方的任务发到 `you>` 提示符。这个步骤会使用你配置的模型。回答完成后输入 `/exit` 回到 Shell，在同一项目里重新打开最近的会话。

```sh
echidna session list
echidna --config "$CONFIG" chat --resume latest
```

当前 Shell 的 `$PROJECT` 保留临时项目路径。长期使用时，在自己的项目根目录初始化一次即可。新项目把记录放在 `.echidna/`。工具以当前系统账号运行，运行时没有内置沙箱或逐次执行确认。使用远程模型时，选入请求的内容会发送给相应服务。

</details>

> 读取 notes.txt，给维护者写一条 SDK 升级提示。旧配置的超时是 5 秒，请写出新版的等价值、单位，以及还需要实际验证的部分。

**5 秒等于 5000 毫秒。** 读文档就能完成换算。要判断程序实际用了哪个单位，还要运行对应版本，复查它处理输入的结果。

<a id="命令回执与终端"></a>

## 02 / 命令回执与会话终端

下面换到有命令工具的会话，用两个 Python 示例函数检查单位。终端上半段是手动复核，随后查询的是 **Agent 先前运行脚本时保存的回执**。两次执行各有自己的结果。

<p>
  <a href="assets/cli-receipt.png"><picture>
    <source media="(max-width: 680px)" srcset="assets/cli-receipt-mobile.png">
    <img src="assets/cli-receipt.png" width="100%" alt="终端中复查超时换算脚本，读取 Agent 已保存的命令回执。退出码为 0，输出采集完整。">
  </picture></a>
</p>

<p align="right"><sub>本地 CLI 实录 · <a href="assets/readme-visuals.md">脚本与截图来源</a> · <a href="https://github.com/F0und-icu/echidna-web#command-map">在 Web 查看排查路径 ↗</a></sub></p>

**查历史。** 从 `echidna session list` 选择用过 `run_command` 或 `run_commands` 的会话，把 ID 填到下面。上面的写作模板默认只用文件工具，读笔记不会生成命令回执。

```sh
echidna session commands SESSION_ID
echidna session commands SESSION_ID --json
```

<details>
<summary>退出码为 0，为什么输出仍可能不完整？</summary>

| 想知道什么 | 看哪些字段 |
| --- | --- |
| 调用怎么结束，结果存下来了没有？ | `call_end` 与 `receipt_state` 分别描述调用和保存结果。 |
| 直接进程怎么退出？ | `direct_process`、`exit_code`、`signal`。信号终止可以没有数字退出码，缺失记录保持未知。 |
| 输出完整吗？ | `capture` 记录采集情况。退出码为 `0` 时，输出仍可能截断。`preview_truncated` 只描述预览。 |
| 这条记录对应哪一次执行？ | 用 `call_id`、`child_index` 和 `evidence_ref` 定位原始记录。`observed_at` 保留当时的时间。 |

批次按原顺序逐项显示。停止当前回合会中断直接持有的命令，已写的文件不会自动撤销，后台进程需要另行确认。查看历史或恢复会话都不会重跑这些命令。[回执字段与中断行为](guides/runtime.md#查看命令回执)

</details>

**继续调试。** Agent 可以用 `list_ptys` 找到本会话仍在运行的解释器或调试器，沿用原句柄读写。启用 `script_terminal` 的 Unix 脚本还能请求一个配套终端。[Web 双窗口](https://github.com/F0und-icu/echidna-web#terminal)只读显示两个进程。切换页面会保留现场，原运行时退出后，`/resume` 无法还原进程内存。[持续交互与分屏](guides/runtime.md#在同一会话继续调试)

<a id="系统图"></a>

## 03 / 一条命令经过哪些步骤

一个原生会话绑定一个 Agent 定义，运行一个 AgentLoop。模型决定调用工具后，运行时先保存模型回复，再执行命令。进入下一次模型请求前，还要把工具结果和对应的调用一起保存。

<p>
  <a href="assets/session-flow-still.png"><picture>
    <source media="(prefers-reduced-motion: reduce) and (max-width: 680px)" srcset="assets/session-flow-mobile-still.png">
    <source media="(prefers-reduced-motion: reduce)" srcset="assets/session-flow-still.png">
    <source media="(max-width: 680px)" srcset="assets/session-flow-mobile.gif">
    <img src="assets/session-flow.gif" width="100%" alt="一个会话的工具调用。上下文传给模型，模型回复写入检查点，命令执行后配对保存工具结果，再进入下一步。">
  </picture></a>
</p>

<p align="right"><sub>执行顺序示意 · <a href="assets/session-flow-still.png">静态图</a> · <a href="assets/architecture-overview.svg">多会话架构</a> · <a href="guides/architecture.md">源码导览 ↗</a></sub></p>

<a id="任务上下文"></a>

### 在一个会话里切换任务

写完迁移说明，可以转去排查测试，再回头改原文。Echidna 保留会话历史，每次为当前输入选择相关材料和必要约束。

- **选择历史**　默认先由本地检索找候选，再额外请求主模型判断关联。将 `[runtime]` 下的 `task_selection` 设为 `false` 可关闭额外请求。Web 的 **Context** 开关按 Chat 保存。
- **查看余量**　`/context` 分开显示当前估算、上次成功计划和本次超限的缺口。默认高压力时自动请求模型生成交接摘要，会占用额度。用 `auto_compact = false` 关闭后仍可手动 `/compact`。
- **停止后继续**　遇到可恢复的停止，用 `/resume` 重建模型会话。已经退出 CLI 时用 `chat --resume latest`，也可指定会话 ID。

[上下文选择图解](guides/task-context.md) · [压缩与请求预算](guides/runtime.md#压缩与请求预算) · [导出会话](guides/runtime.md#导出与诊断)

<details>
<summary>让多个会话在 Command Map 里协作</summary>

[Echidna Web](https://github.com/F0und-icu/echidna-web) 在运行时之外维护任务图。在 **Command Map** 中，主控可以先用 `model_preflight`、`model_recommend`、`model_apply` 检查和设置子会话模型。应用成功只确认配置生效。子会话通过 `task_claim` 原子认领任务，以 `report_submit` 交回证据。主控审核后可以用 `task_advance` 追加验证或重新判断问题，最终用 `mission_finish` 将每条验收条件关联到已接受的报告。

同一 Mission 的子任务共享知识图。主控可以沿用已有结果、只提供原件、安排独立判断或对照冲突证据。跨 Mission 复用需明确选择已审核资料。改变路线时保留用户目标、权限和正式验收条件。[项目知识与重新规划](guides/runtime.md#使用项目知识和重新规划)

</details>

<a id="接入模型和工具"></a>

## 04 / 让 Agent 适合你的项目

**[定义 Agent](guides/agents.md)**　编辑 `persona.md`、`work.md` 和 `methods/`，在 `agent.toml` 中声明工具和记忆范围。未指定外部定义时使用内置研究 Agent。

**[接入第三方模型](guides/setup.md#2-配置模型)**　API Key 连接支持 Responses 和流式 Chat Completions。按服务实际支持的能力填写输入类型、工具调用和上下文窗口。

**[检查模型能力](guides/capabilities.md)**　在 Chat 输入 `/capabilities`，或运行 `echidna --config "$CONFIG" capabilities`。查询结果分开显示配置声明、目录信息和有时效的服务观测。查询本身不发起试推理。

**[添加 MCP 工具](guides/setup.md#项目内管理-mcp)**　在 Chat 里让 Agent 注册 HTTP 或本地 stdio 服务，测试、热重载并列出工具。`session` 只在当前会话生效，`project` 在项目内共享。

<details>
<summary><strong>图片与音频</strong>　订阅生图和专用服务</summary>

在 Chat 中用 `/image PATH` 和 `/audio PATH` 为下一轮附加文件。图片可交给[主模型](examples/provider-multimodal.toml)或[独立视觉模型](examples/provider-text-vision.toml)。生成、编辑、语音合成和转写各自需要相应的服务能力。

使用 Codex 订阅时，在主连接的能力映射中声明 `hosted_image_generation = true`，可按订阅额度使用内置的 `gpt-image-2`。编辑原图还需 `image_input = true`。已配置的专用图片连接优先。

从[完整模板](examples/README.md)开始，先定义所用的 Provider 和能力映射，再按需填写下面的选择项。专用端点使用对应服务的 API Key。将示例名称替换为配置中的实际值。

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

专用映射分别声明 `image_generation` 或 `image_edit`、`speech_generation`、`audio_transcription`。支持托管生图的 API Key 连接可设置 `hosted_image_model` 和 `hosted_image_quality`。生成图片单文件上限 32 MiB，本地音频输入上限 25 MiB。

</details>

## 指南

[接入与登录](guides/setup.md) · [Agent 定义](guides/agents.md) · [日常操作](guides/runtime.md) · [JSONL 客户端示例](guides/chat-events.md) · [架构与开发](guides/architecture.md) · [反馈问题](https://github.com/F0und-icu/echidna-agent/issues)

<details>
<summary>历史 CLI 下载与兼容性</summary>

[v0.0.3](https://github.com/F0und-icu/echidna-agent/releases/tag/v0.0.3) 预编译包只包含当时的 CLI。本文介绍的新版能力、媒体记录和会话终端需要当前源码。升级时配套更新 CLI 与 Web。不要用旧版恢复包含新事件的会话。

[macOS arm64](https://github.com/F0und-icu/echidna-agent/releases/download/v0.0.3/echidna-0.0.3-aarch64-apple-darwin.tar.gz) · [Linux x86_64](https://github.com/F0und-icu/echidna-agent/releases/download/v0.0.3/echidna-0.0.3-x86_64-unknown-linux-gnu.tar.gz) · [Windows x86_64](https://github.com/F0und-icu/echidna-agent/releases/download/v0.0.3/echidna-0.0.3-x86_64-pc-windows-msvc.tar.gz) · [SHA256SUMS](https://github.com/F0und-icu/echidna-agent/releases/download/v0.0.3/SHA256SUMS)

Linux 包在 Ubuntu 24.04 上构建，更早的系统尚未验证。Windows 版缺少订阅凭据存储、stdio MCP、会话删除、RSI 脚本发布和目录项同步，意外断电后的持久性尚未验证。工作台安装器支持 macOS 和 Linux。

</details>

---

<p align="center"><sub><a href="#快速开始">快速开始 ↑</a> · <a href="assets/readme-banner-still.png">静态封面</a> · <a href="assets/readme-visuals.md">配图与重建</a> · <a href="CHANGELOG.md">更新日志</a></sub></p>
