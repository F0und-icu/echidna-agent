# Echidna Agent

[English](README.en.md) · [快速开始](#快速开始) · [命令回执](#命令回执与终端) · [指南](#指南) · [更新日志](CHANGELOG.md)

Echidna 是用 Rust 编写的本地 Agent 运行时。你可以在终端里让 Agent 读项目、执行命令、调试程序，退出后再从保存的会话继续。用 Markdown 定义它的工作方法，用 TOML 选择模型和工具。CLI 可以独立运行，也可以接入 [Echidna Web](https://github.com/F0und-icu/echidna-web) 管理多条会话。

<a href="assets/cli-receipt.png"><picture>
  <source media="(max-width: 680px)" srcset="assets/cli-receipt-mobile.png">
  <img src="assets/cli-receipt.png" width="100%" alt="终端中复查超时换算脚本，读取 Agent 已保存的命令回执。退出码为 0，输出采集完整。">
</picture></a>

同一份配置里的 `5`，旧版按秒解释，新版按毫秒解释。上图先在 Shell 里复核示例脚本，再查 Agent 之前那次执行的回执。两次执行有各自的结果。[截图与样例说明](assets/readme-visuals.md) · [在 Web 中查看这个问题的排查过程](https://github.com/F0und-icu/echidna-web#command-map)

## 快速开始

### 选一种安装方式

**想先看看效果**，可以在 macOS 或 Linux 上安装 CLI 和 Web，启动无需账号的本地演示。准备好 curl、Bash、Git、Rust 和 rustup、C 编译工具、Node.js 22.16+ 及 npm。安装器从两个仓库的 `main` 构建，首次运行需要联网。

```sh
curl -fsSL https://raw.githubusercontent.com/F0und-icu/echidna-web/main/scripts/install.sh -o install-echidna.sh
bash install-echidna.sh
"$HOME/.local/bin/echidna-web" --demo
```

打开 [127.0.0.1:8765](http://127.0.0.1:8765)。CLI 会读取临时项目里的笔记，本机测试服务提供模型回复。按 `Ctrl+C` 退出并清理演示。安装目录、更新和固定版本见 [工作台安装指南](https://github.com/F0und-icu/echidna-web/blob/main/docs/guide.md#installation)。

**只用 CLI**，准备 Git、rustup 和系统编译工具，按下面的步骤从源码构建。仓库指定 Rust 1.93.1。以下命令在同一个终端中执行。

```sh
git clone https://github.com/F0und-icu/echidna-agent.git
cd echidna-agent
cargo build --locked --release
export PATH="$PWD/target/release:$PATH"
echidna --version
```

已用工作台安装器的用户可直接执行 `export PATH="$HOME/.local/bin:$PATH"`，从[配置模板](examples/README.md)下载需要的 TOML，跳过源码构建。

### 连接模型

从源码目录复制一份文本模型配置。如果已经下载模板或有现成配置，可跳过复制，直接将 `CONFIG` 设为该文件的绝对路径。配置存放在仓库外，启动时通过 `--config` 指定。

```sh
CONFIG="$HOME/.config/echidna/provider.toml"
mkdir -p "$HOME/.config/echidna"
cp -n examples/provider.toml "$CONFIG"
chmod 600 "$CONFIG"
```

编辑 `"$CONFIG"`，填写服务的 `base_url`、`model` 和实际能力。按[密钥说明](guides/setup.md#环境变量与密钥)在当前终端导出模板引用的 `CYBER_AGENT_PRIMARY_API_KEY`。使用订阅时改用 [Codex](guides/setup.md#codex-兼容订阅登录) 或 [ChatGPT](guides/setup.md#chatgpt-订阅登录) 的模板和登录步骤。

```sh
echidna --config "$CONFIG" doctor
```

看到 `"status": "ready"` 表示本地配置通过检查。`doctor` 不读取环境变量里的密钥，也不向模型或 MCP 服务发请求。首次提交任务时再核对服务响应。

### 让 Agent 写一条迁移说明

下面用新目录试跑。`init` 创建项目记录，`agent init` 从技术写作模板生成可编辑的 Agent。`agent check` 在本地检查定义、工具和静态上下文预算。

```sh
PROJECT=$(mktemp -d)
cd "$PROJECT"
echidna init
printf '%s\n' 'SDK 1: timeout is in seconds.' 'SDK 2: timeout is in milliseconds.' > notes.txt
echidna agent init ./my-agent --id my-writer --from technical-writing
echidna --config "$CONFIG" agent check ./my-agent
echidna --config "$CONFIG" chat --agent ./my-agent
```

在 `you>` 提示符后输入下面这段话。这里会使用你配置的模型。

> 读取 notes.txt，给维护者写一条 SDK 升级提示。原先的超时设置是 5 秒，请写出新版的等价值，注明单位，并列出还没有实际验证的部分。

可以核对回答是否写明 **5000 毫秒**。这一步只要求读文档和换算。要证明某个 SDK 的实际行为，还需要运行对应版本的程序。

输入 `/exit` 回到 Shell。在同一项目目录中列出会话，再打开最近一条。

```sh
echidna session list
echidna --config "$CONFIG" chat --resume latest
```

临时项目路径保存在当前 Shell 的 `$PROJECT` 中。长期使用时，在自己的项目根目录初始化一次即可。新项目使用 `.echidna/`。工具以当前系统账号运行，运行时没有内置沙箱或逐次执行确认。使用远程模型时，选入请求的内容会发送给相应服务。

## 命令回执与终端

**复查已经执行的命令。** 在使用过 `run_command` 或 `run_commands` 的项目中，从 `echidna session list` 复制会话 ID，替换下面的 `SESSION_ID`。上面的写作模板默认只需要文件工具，读笔记不会产生 Shell 回执。

```sh
echidna session commands SESSION_ID
echidna session commands SESSION_ID --json
```

| 想知道什么 | 看哪些字段 |
| --- | --- |
| 调用怎么结束，结果存下来了没有？ | `call_end` 与 `receipt_state` 分别描述调用和保存结果。 |
| 直接进程怎么退出？ | `direct_process`、`exit_code`、`signal`。信号终止可以没有数字退出码，缺失记录保持未知。 |
| 输出完整吗？ | `capture` 记录采集情况。退出码为 `0` 时，输出仍可能截断。`preview_truncated` 只描述预览。 |
| 这条记录对应哪一次执行？ | 用 `call_id`、`child_index` 和 `evidence_ref` 定位原始记录。`observed_at` 保留当时的时间。 |

批次按原顺序逐项显示。停止当前回合会中断直接持有的命令，已写的文件不会自动撤销，后台进程需要另行确认。查看历史或恢复会话都不会重跑这些命令。[回执字段与中断行为](guides/runtime.md#查看命令回执)

**继续仍在运行的程序。** 需要保留解释器变量或调试断点时，Agent 可以用 `list_ptys` 找回当前会话持有的终端，沿用原句柄读写。启用 `script_terminal` 的 Unix 脚本还可以请求一个配套终端。Web 只读显示这两个窗口。切换页面不会结束进程，原运行时退出后，`/resume` 无法恢复进程内存。[持续交互与分屏](guides/runtime.md#在同一会话继续调试)

## 任务上下文

一条会话可以先写迁移说明，再讨论测试，最后回到原文。Echidna 保留会话历史，每次为当前输入选择相关材料和必要约束。

- **继续旧任务** 时，默认由本地检索找候选，再由主模型单独判断哪些历史相关。将 `[runtime]` 下的 `task_selection` 设为 `false` 可关闭额外请求。Web 的 **Context** 开关按 Chat 保存。
- **接近窗口上限** 时，用 `/context` 查看本地预算估算。`/compact` 会请求模型生成交接摘要，消耗模型额度。
- **遇到可恢复的停止** 时，在当前 Chat 输入 `/resume` 重建模型会话。已经退出 CLI 时用 `chat --resume latest`，也可指定会话 ID。

[上下文选择过程](guides/task-context.md) · [压缩与请求预算](guides/runtime.md#压缩与请求预算) · [导出会话](guides/runtime.md#导出与诊断)

## 接入模型和工具

| 需要什么 | 做法 |
| --- | --- |
| 更换 Agent 的工作方式 | 修改 `persona.md`、`work.md` 和 `methods/`，在 `agent.toml` 中声明工具和记忆范围。未指定外部定义时使用内置研究 Agent。[Agent 定义](guides/agents.md) |
| 接入第三方模型 | API Key 连接支持 Responses 和流式 Chat Completions。按服务实际支持填写工具调用、输入类型与上下文窗口。[配置说明](guides/setup.md#2-配置模型) |
| 查模型是否适合任务 | 在 Chat 输入 `/capabilities`，或运行 `echidna --config "$CONFIG" capabilities`。配置声明、目录信息和有时效的服务观测分别展示。查询本身不发起试推理。[能力画像](guides/capabilities.md) |
| 添加 MCP 工具 | 在 Chat 里让 Agent 注册、测试、热重载并列出工具。`session` 只在当前会话生效，`project` 在项目内共享。[HTTP 和本地 stdio MCP](guides/setup.md#项目内管理-mcp) |

### 图片与音频

在 Chat 中用 `/image PATH` 和 `/audio PATH` 为下一轮附加文件。图片可交给[主模型](examples/provider-multimodal.toml)或[独立视觉模型](examples/provider-text-vision.toml)。生成、编辑、语音合成和转写各自需要相应的服务能力。

使用 Codex 订阅时，在主连接的能力映射中声明 `hosted_image_generation = true`，可按订阅额度使用内置的 `gpt-image-2`。编辑原图还需 `image_input = true`。已配置的专用图片连接优先。

<details>
<summary>配置专用媒体连接</summary>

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

## 系统图

一个原生会话绑定一个 Agent 定义，运行一个 AgentLoop。模型请求、工具调用、执行回执和检查点由该会话管理。需要多条会话协作时，[Web 工作台](https://github.com/F0und-icu/echidna-web) 在运行时之外维护任务图。

[![Web 协调主控和子会话。每个原生会话有独立的 Agent 定义、上下文、工具和检查点。](assets/architecture-overview.svg)](assets/architecture-overview.svg)

在 **Command Map** 中，主控可以先用 `model_preflight`、`model_recommend`、`model_apply` 检查和设置子会话模型。应用成功只确认配置生效。子会话通过 `task_claim` 原子认领任务，以 `report_submit` 交回证据。主控审核后可以用 `task_advance` 追加验证或重新判断问题，最终用 `mission_finish` 将每条验收条件关联到已接受的报告。

同一 Mission 的子任务共享知识图。主控可以沿用已有结果、只提供原件、安排独立判断或对照冲突证据。跨 Mission 复用需明确选择已审核资料。改变路线时保留用户目标、权限和正式验收条件。[项目知识与重新规划](guides/runtime.md#使用项目知识和重新规划)

## 指南

[接入与登录](guides/setup.md) · [Agent 定义](guides/agents.md) · [日常操作](guides/runtime.md) · [JSONL 客户端示例](guides/chat-events.md) · [架构与开发](guides/architecture.md) · [反馈问题](https://github.com/F0und-icu/echidna-agent/issues)

<details>
<summary>历史 CLI 下载与兼容性</summary>

[v0.0.3](https://github.com/F0und-icu/echidna-agent/releases/tag/v0.0.3) 预编译包只包含当时的 CLI。本文介绍的新版能力、媒体记录和会话终端需要当前源码。升级时配套更新 CLI 与 Web。不要用旧版恢复包含新事件的会话。

[macOS arm64](https://github.com/F0und-icu/echidna-agent/releases/download/v0.0.3/echidna-0.0.3-aarch64-apple-darwin.tar.gz) · [Linux x86_64](https://github.com/F0und-icu/echidna-agent/releases/download/v0.0.3/echidna-0.0.3-x86_64-unknown-linux-gnu.tar.gz) · [Windows x86_64](https://github.com/F0und-icu/echidna-agent/releases/download/v0.0.3/echidna-0.0.3-x86_64-pc-windows-msvc.tar.gz) · [SHA256SUMS](https://github.com/F0und-icu/echidna-agent/releases/download/v0.0.3/SHA256SUMS)

Linux 包在 Ubuntu 24.04 上构建，更早的系统尚未验证。Windows 版缺少订阅凭据存储、stdio MCP、会话删除、RSI 脚本发布和目录项同步，意外断电后的持久性尚未验证。工作台安装器支持 macOS 和 Linux。

</details>
