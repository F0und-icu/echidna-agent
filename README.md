<p align="center">
  <a href="assets/readme-banner-still.png"><picture>
    <source media="(prefers-reduced-motion: reduce)" srcset="assets/readme-banner-still.png">
    <img src="assets/readme-banner.gif" alt="Echidna — a configurable local Agent Harness. Shape the work. Keep the trail." width="100%">
  </picture></a>
</p>

<p align="right"><sub>原创流程示意 · <a href="assets/readme-banner-still.png">静态封面</a> · <a href="assets/readme-visuals.md">图片来源与重建</a></sub></p>

<p align="center"><strong>简体中文</strong> · <a href="README.en.md">English</a></p>

<p align="center">
  <a href="#快速开始">快速开始</a> ·
  <a href="#系统图">系统图</a> ·
  <a href="#任务上下文">任务上下文</a> ·
  <a href="#命令回执与终端">命令回执与终端</a> ·
  <a href="CHANGELOG.md">更新日志</a> ·
  <a href="#指南">指南</a>
</p>

---

Echidna 是面向个人使用的本地优先 Agent Harness，以 Rust 编写。内置漏洞研究定义，
也支持用本地文件配置人格、工作范围和方法，适用于技术写作等任务。CLI 独立运行；
可选 Web 工作台在 Harness 之外协调多个独立 Session。每个 Native Session 只有一个 AgentLoop。

<a href="assets/capabilities.svg"><picture>
  <source media="(max-width: 680px)" srcset="assets/capabilities-mobile.svg">
  <img src="assets/capabilities.svg" width="100%" alt="能力图解：可编辑 Agent、工具、任务上下文、会话恢复、图像输入与可查记录。">
</picture></a>

项目文件、工具执行和会话记录保存在本地；若配置远端模型，所选请求内容会发送给该 Provider。
工具按当前用户权限执行，Harness 不内置沙箱或执行确认层。

| 想做什么 | 从哪里开始 |
| --- | --- |
| 选一个能看图或处理长文档的模型 | 用 [能力画像](guides/capabilities.md) 区分配置声明、服务观测和同条件下的核验结果。 |
| 让多个会话排查同一个问题 | 在 [Command Map](#系统图) 里给出目标和验收条件，主控根据证据继续拆解或改换路线。 |
| 复查一次命令，或继续上次的交互 | 在 [命令回执与终端](#命令回执与终端) 中区分已保存的结果与当前进程。 |

## 快速开始

### CLI + Web 工作台

在 macOS 或 Linux 上运行统一安装入口。它从公开源码构建并安装 `echidna` 与 `echidna-web`；
首次安装需要 curl、Bash、Git、Rust/rustup、C 编译工具链、Node.js 22.16+ 和 npm。
安装器不会安装系统依赖；macOS 使用 Command Line Tools，Linux 需要发行版的构建工具。

```sh
curl -fsSL https://raw.githubusercontent.com/F0und-icu/echidna-web/main/scripts/install.sh -o install-echidna.sh && bash install-echidna.sh
```

默认安装到 `~/.local/share/echidna-workbench`（遵循 `XDG_DATA_HOME`），命令位于 `~/.local/bin`。
重跑安装器更新 CLI 和 Web。目录选项与版本固定见 [Web 安装指南](https://github.com/F0und-icu/echidna-web/blob/main/docs/guide.md#installation)。

**离线演示**

```sh
"$HOME/.local/bin/echidna-web" --demo
```

启动后打开[本地工作台](http://127.0.0.1:8765)。

**连接项目**

在新项目根目录先运行一次 `"$HOME/.local/bin/echidna" init`。已有项目沿用原目录和配置。

```sh
"$HOME/.local/bin/echidna-web" --project /path/to/project --config /path/to/provider.toml
```

### 只用 CLI：v0.0.3 Release

以下为历史版本的预编译包。使用本文的能力画像、Agent 终端和任务图联动功能时，请从两个仓库的 `main` 一起构建。新版保存的会话可能需要新版 CLI 才能继续。

从[最新 Release](https://github.com/F0und-icu/echidna-agent/releases/latest)下载；解压前校验
[SHA256SUMS](https://github.com/F0und-icu/echidna-agent/releases/download/v0.0.3/SHA256SUMS)。

| 平台 | 架构 | CLI 压缩包 |
| --- | --- | --- |
| macOS | arm64 | [下载](https://github.com/F0und-icu/echidna-agent/releases/download/v0.0.3/echidna-0.0.3-aarch64-apple-darwin.tar.gz) |
| Linux | x86_64（glibc） | [下载](https://github.com/F0und-icu/echidna-agent/releases/download/v0.0.3/echidna-0.0.3-x86_64-unknown-linux-gnu.tar.gz) |
| Windows | x86_64 | [下载](https://github.com/F0und-icu/echidna-agent/releases/download/v0.0.3/echidna-0.0.3-x86_64-pc-windows-msvc.tar.gz) |

压缩包仅含 CLI。Windows 不支持订阅凭据存储、stdio MCP、Session 删除或 RSI 脚本发布；
目录项同步也不可用，因此意外关机后的持久性尚未验证。Windows 也不支持上方 Web 安装器。
Linux 构建于 Ubuntu 24.04，旧系统兼容性尚未验证。各平台启动冒烟不等于全部功能已验收。

安装配置后，将 `ECHIDNA_BIN` 指向 CLI（例如安装器默认的 `~/.local/bin/echidna`，
或 Release 解压出的文件）。`doctor` 只检查本地配置；提交 Chat 输入后才请求模型。
示例配置使用 Responses。支持 API Key 的连接还可设置 `wire_api = "chat_completions"`，使用流式 Chat Completions。参见[接入指南](guides/setup.md)。

```sh
ECHIDNA_BIN="$HOME/.local/bin/echidna"
"$ECHIDNA_BIN" init
"$ECHIDNA_BIN" --config /path/to/provider.toml doctor
"$ECHIDNA_BIN" --config /path/to/provider.toml chat
```

## 图片与音频

本源码版本支持在 Chat 中使用 `/image <路径>` 和 `/audio <路径>` 添加本地文件，
并通过显式配置的 Provider 生成、编辑图片，合成语音或转写音频。Web 工作台可展示
持久化的图片和音频；重新打开 Session 时继续使用原有 Artifact。

使用 [Codex 订阅](guides/setup.md#codex-兼容订阅登录)时，在主连接的能力映射中设置
`hosted_image_generation = true` 即可直接在 Chat 请求生图。订阅图片工具使用
`gpt-image-2` 和当前订阅额度，无需另填 API Key 或 `hosted_image_model`。
同时声明 `image_input = true` 可编辑已有图片。专用图片连接优先。

媒体操作不会从模型名称自动推断。下面是在现有配置中添加的选择项示例；各 mapping
须先按[配置模板](examples/README.md)定义完整字段，并仅声明对应模型实际支持的能力：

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

可只填写需要的操作。独立图片、语音和转写端点使用所选 Provider 的 API Key，
订阅连接不自动获得这些端点能力；实际模型、格式与权限以服务方支持为准。
专用图片输出支持 PNG/JPEG，语音支持 MP3、WAV、Opus、AAC 和 FLAC。请求记录显示
实际返回的用量；服务方未返回时不会当作零。生成图片单文件限 32 MiB，本地音频
输入限 25 MiB，音频格式需与扩展名相符。以上能力以本源码版本为准，已发布的
v0.0.3 二进制不包含本次更改。
旧版程序无法读取新的媒体事件；包含这些事件的 Session 不应使用旧版恢复。

## 系统图

独立 CLI 从一个 Session 开始。需要时，Web 可在进程外用共享任务图协调多个子 Session；
Provider 配置可复用，而每个 Session 单独绑定 Agent 定义、上下文和历史。

例如排查月末账差，主控可以让一个会话独立核账，另一个会话实现对账工具。
如果去重后仍有差异，主控可以沿用已验收的结果检查退款，也可以让新会话从原始流水重新判断。
改换路线时，用户给定的目标、权限和验收条件始终保留。

| 阶段 | Command Map 的原生工具 |
| --- | --- |
| 选模 | 主控通过 `model_preflight`、`model_recommend` 比较输入类型、上下文和渠道状态，用 `model_apply` 为子会话应用并回读配置。 |
| 派工 | 主控用 `worker_create` 和 `task_launch` 建立首批任务。子会话用无参数的 `task_claim` 原子认领当前任务。 |
| 复核 | 子会话用 `report_submit` 提交检查与证据。主控用 `report_review` 通过或退回，用 `task_advance` 继续、转向或结束分支。 |
| 验收 | 主控用 `mission_finish` 将每项验收条件关联到已接受的报告。单独提交报告或最终答复并收到匹配的成功回执后，当前回合直接结束。 |

这些工具由 Web 通过本机协调端口提供给相应角色。普通 Chat 可使用 `/capabilities` 离线查看项目画像。画像会区分模型声明、最近观测和未知项。选模时可以查询服务目录，实际推理结果仍需单独核实。

[![Echidna 架构：可选 Web 协调器连接独立 Native Sessions，每个 Session 各有一个 AgentLoop。](assets/architecture-overview.svg)](assets/architecture-overview.svg)

## 任务上下文

Chat 输入框旁的 **Context** 控制是否额外请求模型挑选历史，默认开启。关闭后由本地逻辑保留当前输入、相关历史和约束，同一会话仍可继续工作。CLI 可在配置的 `[runtime]` 中设置 `task_selection`。

Command Map 默认按任务关联提供材料。主控可为单条指令开启 `task_selection`，并单独选择共享上下文、仅看原件、独立判断或综合比较。每个 Mission 保留自己的问题和判断。跨 Mission 引用须从项目库明确选取已审核材料。详见[项目知识与重新规划](guides/runtime.md#使用项目知识和重新规划)。

[![自动任务上下文：本地检索、有界选择与纠正、上下文编译和完整 Session 历史。](assets/task-context-flow.svg)](assets/task-context-flow.svg)

## 命令回执与终端

在项目目录执行 `echidna session commands SESSION_ID --json`，可分别核对调用结束原因、直接进程结果、输出是否截断和原始记录时间。批量命令逐项展示，缺失的结果保留为未知。

需要跨回合保留解释器或调试进程时，Agent 可用 `list_ptys` 找到当前会话持有的终端。Unix 脚本可在启用 `script_terminal` 后请求一个配套终端。Web 只展示所选会话的终端，切换页面不会结束进程。原运行时退出后，查看历史或 `/resume` 都无法恢复进程内存。详见[持续交互](guides/runtime.md#在同一会话继续调试)。

## 指南

[配置与接入](guides/setup.md) · [Agent 定义](guides/agents.md) · [任务上下文](guides/task-context.md) ·
[日常使用](guides/runtime.md) · [架构与开发](guides/architecture.md) ·
[能力画像与选模](guides/capabilities.md) · [配置模板](examples/README.md) · [更新日志](CHANGELOG.md)
