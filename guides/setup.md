# 配置与接入

[返回首页](../README.md) · [English](setup.en.md)

命令按仓库根目录起步，并在同一终端中执行；进入研究目录后继续使用 `ECHIDNA_BIN`。

[1. 构建](#1-构建) · [2. 配置模型](#2-配置模型) · [环境变量与密钥](#环境变量与密钥) · [项目内管理 MCP](#项目内管理-mcp) · [可选远程 HTTP MCP 工具](#可选远程-http-mcp-工具) · [可选本地 stdio MCP 工具](#可选本地-stdio-mcp-工具) · [ChatGPT 订阅登录](#chatgpt-订阅登录) · [Codex 兼容订阅登录](#codex-兼容订阅登录) · [单个多模态模型](#单个多模态模型) · [文本与视觉模型分开配置](#文本与视觉模型分开配置) · [3. 建立研究项目](#3-建立研究项目)

---

当前主要面向 macOS。需要 Git 和 Rust/rustup；仓库通过
[`rust-toolchain.toml`](../rust-toolchain.toml) 固定 Rust 1.93.1。
外部分析工具按任务需要自行准备。

## 1. 构建

```sh
git clone --branch main --single-branch https://github.com/F0und-icu/echidna-agent.git
cd echidna-agent
cargo build --locked --release

ECHIDNA_BIN="$PWD/target/release/echidna"
"$ECHIDNA_BIN" --version
```

后续命令在同一个终端执行，继续使用 `ECHIDNA_BIN`。

## 2. 配置模型

模板和常规开发、验收默认使用至少 **272,000 tokens** 的上下文窗口；模型明确支持
**1M** 时使用其实际声明的 1M 窗口。通过能力映射或模型目录导入设置容量，不按模型名猜测。

按使用方式选择完整模板，保存到代码仓库之外：

六份模板的字段、默认值、可选设置及复制步骤见[配置模板索引](../examples/README.md)。

| 使用方式 | 完整模板 | 图像处理 |
| --- | --- | --- |
| 纯文本模型 | [provider.toml](../examples/provider.toml) | `disabled`，不接收图像 |
| 单个多模态模型 | [provider-multimodal.toml](../examples/provider-multimodal.toml) | `primary_direct`，主模型直接接收图像 |
| 文本主模型 + 独立视觉模型 | [provider-text-vision.toml](../examples/provider-text-vision.toml) | `secondary_tool`，视觉模型分析图像，主模型使用其观察结果继续研究 |
| 文本模型 + 远程 MCP 工具 | [provider-mcp.toml](../examples/provider-mcp.toml) | `chat` 启动时发现延迟暴露的远程工具 |

下面以纯文本模板为例；需要图像能力时，将复制命令的源文件换成对应模板：

```sh
mkdir -p "$HOME/.config/echidna"
cp -n examples/provider.toml "$HOME/.config/echidna/provider.toml"
chmod 600 "$HOME/.config/echidna/provider.toml"
```

编辑该文件，填写服务地址和模型，并按服务实际能力核对窗口和各项能力声明。
模板中的地址和模型名是示例，窗口默认272K；按服务实际能力调整，`cp -n` 保留已有文件。
这里的路径由命令显式传入，程序不会自动发现它。

主模型与独立视觉模型分别选择流式协议。保留示例中的 `binding = "http_sse"`，
根据服务文档填写下面的字段。

| 接口 | `wire_api` | 相对于 `base_url` 的请求路径 |
| --- | --- | --- |
| Responses | `"responses"` | `/responses` |
| Chat Completions | `"chat_completions"` | `/chat/completions` |

例如，请求地址为 `https://provider.example/v1/chat/completions` 时，
将 [provider.toml](../examples/provider.toml) 中对应的 `base_url` 改为
`"https://provider.example/v1"`，填写实际的模型或部署 ID 并选择 `"chat_completions"`。
使用 `api_key` 或 `credential_ref`。订阅连接仍使用 Responses。

Chat Completions 每次发送完整 `messages`，能力映射必须设置 `incremental_input = false`，
并关闭或省略 `hosted_image_generation`。主模型需支持流式函数调用。
按服务实际支持情况声明图片输入、JSON 输出、推理强度、窗口与用量。
开启 `usage_reporting` 会请求 `stream_options.include_usage`。服务需要返回用量、
完成原因及终止标记 `[DONE]`，缺失的用量不会计为零。
未提供模型目录时可直接填写配置中的 `model` 和能力映射。

### 环境变量与密钥

模板通过 `credential_ref` 读取密钥；服务地址、模型名和能力声明仍写在 TOML 中。
在启动 Echidna 的同一个终端设置：

```sh
export CYBER_AGENT_PRIMARY_API_KEY='replace-with-your-primary-key'
# 仅在使用独立视觉模型时设置。
export CYBER_AGENT_VISION_API_KEY='replace-with-your-vision-key'
```

对应的 Provider 配置使用 `credential_ref = "CYBER_AGENT_PRIMARY_API_KEY"`，
视觉 Provider 使用 `credential_ref = "CYBER_AGENT_VISION_API_KEY"`。
两者独立读取，各用一个变量名；程序不会回退到另一个角色的密钥或 `OPENAI_API_KEY`。
自定义名称须符合 `CYBER_AGENT_*_API_KEY` 格式，且仅含大写字母、数字和下划线。

程序**不会自动加载 `.env` 文件**。如果使用自行维护的可信 env 文件，需先在 shell 中加载并导出变量。
也可以在本地 TOML 中用 `api_key = "…"` 替换 `credential_ref`；每个 Provider 必须且只能选择一种。
真实密钥及配置保存在仓库之外，不要提交到 Git。

### 项目内管理 MCP

在已初始化项目的 Chat 中，Agent 可以用 `tool_search` 搜索 `mcp server management`，找到八个延迟加载的管理工具。
例如，可以直接说“将已安装的本地 MCP 服务接入当前项目，测试并重载，然后列出它的工具”。
管理操作不需要打开 Web 设置页，也没有额外的确认弹窗。请只注册可信的可执行文件和地址。

如果只在这条对话使用，请让 Agent 在注册和重载时都传入 `"scope":"session"`。
重新打开这条会话时会恢复连接，其他会话不会加载它。使用 `"scope":"project"`
可在项目内共享。新名称默认属于项目，已登记的名称默认沿用原作用域。
`"session":"current"` 只指定重载哪条连接，不能把项目登记改成会话登记。

| 工具 | 用途 |
| --- | --- |
| `mcp_list` | 列出登记、启用状态和本会话的连接，可用 `scope` 筛选 |
| `mcp_register` | 新增或完整替换同名配置。默认启用，保存前先验证连接和目录 |
| `mcp_test` | 用独立连接测试保存的配置，不执行业务调用 |
| `mcp_enable` | 用 `enabled` 暂停或重新启用服务 |
| `mcp_reload` | 应用指定 `name` 的修改。省略名称则重载全部服务 |
| `mcp_tools` | 分页查看当前目录的远端原名、本地名和输入输出 Schema |
| `mcp_remove` | 删除指定作用域的登记。对继承的配置只在该范围内屏蔽 |
| `mcp_status` | 查看配置版本、运行版本、最近错误和是否还需重载 |

下面是同一个 Chat 中的原生工具调用示例。请把路径换成已安装的服务程序。

```jsonl
{"tool":"tool_search","arguments":{"query":"mcp server management"}}
{"tool":"mcp_register","arguments":{"name":"demo-mac","scope":"project","transport":"stdio","command":"/path/to/.venv/bin/python","args":["-I","-m","demo_mcp"],"protocol_version":"2025-11-25","enabled":true}}
{"tool":"mcp_test","arguments":{"name":"demo-mac","discover_tools":true,"timeout_ms":15000}}
{"tool":"mcp_reload","arguments":{"name":"demo-mac","scope":"project","session":"current"}}
{"tool":"mcp_tools","arguments":{"name":"demo-mac"}}
{"tool":"mcp_status","arguments":{"name":"demo-mac"}}
```

重载所在的批次结束后，用 `tool_search` 搜索 `mcp_tools` 返回的 `local_name`
或远端原名。模型在下一次请求中即可调用已激活的工具。多个服务提供同名工具时，
用包含服务名和哈希的完整 `local_name` 精确选择。分页时，把 `next_offset`
传给下一次的 `offset`，直到其值为 `null`。每轮对话重新搜索所需的延迟工具。

可在 `mcp_status` 的对应服务条目中核对结果。启用的服务生效后，`connection`
应为 `ready`，`active_version` 与 `config_version` 相同，`reload_required`
为 `false`。重载失败时，`last_error` 会保留失败阶段和具体原因。连接状态来自
上次观察，实时探测请用 `mcp_test`。探测会启动独立的 stdio 进程或建立 HTTP
连接，不调用服务的业务工具。

项目设置保存在 `.echidna/mcp.json`，会话设置保存在
`.echidna/sessions/<id>/mcp.json`，旧项目沿用 `.cyber-agent`。
会话内的同名登记优先。两个范围都有待应用修改时，请按 `scope` 分别重载。注册、启停、
删除先保存为待应用修改。重载成功后，当前批次仍用原目录，下一次模型请求使用新目录。
同一轮内替换或停用已激活的工具时，只要原有请求内容和推理记录能完整保留，
对话就能继续。请求审计中的 `TOOLS_CHANGED` 表示工具定义变化触发了全量请求。
其他正在运行的会话保持原连接，显式重载后才会切换。新 Chat 只继承已生效的项目登记。
重载失败时旧连接和生效配置保持不变，可以修正待应用的配置再重载。
若已注册的项目服务在下次启动时不可用，Chat 会报告故障，仍可通过管理工具修复。
继承的静态配置和 Agent 显式绑定仍需通过启动校验。

注册 stdio 服务时，相对路径以项目根目录为准。HTTP 使用 `transport: "http"` 和
`url`，认证使用下节的专用 `credential_ref`。工具参数会进入会话历史，登记文件是
明文文件，切勿在参数或 `env` 中填写密钥。静态配置和两种登记共用下述协议约束。

### 可选远程 HTTP MCP 工具

使用 [MCP 模板](../examples/provider-mcp.toml)，在 `mcp_servers` 下声明一个或多个远程
Streamable HTTP 工具服务器。每个服务器需要绝对 HTTP(S) `url`，以及
`protocol_version = "2025-11-25"` 或 `protocol_version = "2026-07-28"` 之一。
可选 `timeout_ms` 默认为 60000，限定每次工具调用。HTTP 和 stdio 均可单独配置
`startup_timeout_ms`，限定该服务器启动、初始化和目录发现的总时间；省略时沿用
`timeout_ms`。需要短调用超时但启动较慢时，可设置例如 `timeout_ms = 1000`、
`startup_timeout_ms = 10000`。启动失败会显示服务器名和具体阶段，不跳过或重试。

如果服务器需要 Bearer 认证，只能使用专用引用，例如
`CYBER_AGENT_MCP_EXAMPLE_API_KEY`；不得复用模型 Provider 密钥或订阅账户。在启动
Chat 的同一个终端中导出它：

```sh
export CYBER_AGENT_MCP_EXAMPLE_API_KEY='replace-with-your-MCP-key'
```

`doctor` 不读取 MCP 凭据，也不会连接 MCP 服务器。Chat 启动时会按配置名顺序各解析
一次凭据并发现有限工具目录。压缩和 `/resume` 会复用最近一次成功加载的目录。
静态配置中的远程工具遵循 [Agent 定义](agents.md) 的显式可见性。它们的 schema 与参数按值传给服务端，
MCP 输出在核验前仍只是传输输出。远端断线或结果不完整会停止本轮，不会虚构收据或重放调用。

### 可选本地 stdio MCP 工具

同一个 [MCP 模板](../examples/provider-mcp.toml) 也支持 Unix stdio 服务器，每项在 `url`
和 `command` 中选一个。stdio 当前使用 `protocol_version = "2025-11-25"`：

```toml
[mcp_servers.local]
command = "python3"
args = ["/absolute/path/to/server.py", "--transport", "stdio"]
protocol_version = "2025-11-25"
env = { MY_TOOL_SETTING = "explicit-value" }
timeout_ms = 60000
```

裸命令通过 `PATH` 查找；相对命令路径和可选 `cwd` 相对配置文件所在目录解析，默认
工作目录也是该目录。参数和环境变量保持字面值，不经过 shell 或 `$VAR` 展开。
子进程只继承 `PATH`、`HOME`、`USER`、`LOGNAME`、`TMPDIR`、`TMP`、`TEMP`、`LANG`、
`LC_ALL`、`LC_CTYPE`、`TZ`，再叠加显式 `env`，不会隐式继承 Provider/vendor 密钥。
stdio 不接受 HTTP 的 `credential_ref`；真实环境密钥留在仓库外配置。

`doctor` 不启动子进程。Chat 发现工具后复用同一连接；每个 JSON-RPC 换行帧最多 2 MiB，
每次请求的收发总量最多 8 MiB，目录保持 64 页、1024 项、8 MiB 限制。
stderr 持续排空，只保留字节计数和 I/O 错误类型。取消、超时、EOF 或协议错误会关闭
连接并终止进程组，不自动重启或重放；已发送而没有最终结果的调用仍按未知执行结果处理。
退出时同步回收直接子进程，并终止同组后代；主动脱离该进程组的后代不在此清理范围。

### ChatGPT 订阅登录

使用 [订阅模板](../examples/provider-chatgpt-subscription.toml)，在仓库外保存自己的配置。
将 `auth_store` 改成不经过符号链接的绝对路径私有目录（父目录须已存在），并保留订阅配置中的官方 API 地址。
`chatgpt_subscription` 与 `api_key`、`credential_ref` 互斥。Echidna 自己发起 OAuth
授权，不读取 Codex 或浏览器已有的登录凭据。

```sh
echidna --config /absolute/path/subscription.toml auth login --provider chatgpt
echidna --config /absolute/path/subscription.toml auth status --provider chatgpt
echidna --config /absolute/path/subscription.toml auth models --provider chatgpt
```

登录会打开浏览器；加 `--no-browser` 可改为手动打开输出的授权链接。
浏览器须能访问运行 Echidna 的回环回调地址；跨机器使用时需要转发对应端口。
`status` 只检查本地状态；`models` 使用该账户向服务端查询模型。把返回的模型 slug
填入 `model`，核实并填写能力及窗口后，即可用同一配置运行 `doctor` 和 `chat`。
模板默认272K，明确支持1M时填写或导入实际窗口。HTTP 订阅路径要求 `incremental_input = false`，
不能设置 `max_output_tokens`。登录成功和离线 doctor 不代表账户已获模型使用资格。

```sh
echidna --config /absolute/path/subscription.toml auth logout --provider chatgpt
```

访问令牌在调用前按需刷新；注销会尝试撤销授权并清除本地令牌，结果会说明远端撤销
是否确认。请将认证目录保存在仓库和研究项目之外，目录/文件仅允许当前用户访问。
订阅额度与服务端授权受 [官方预览限制](https://developers.openai.com/siwc/token-sharing-open-source/preview-limitations)
约束，失败不会自动切换为付费 API 或重跑工具。其它供应商的非 API Key 订阅尚未接入。

### Codex 兼容订阅登录

使用 [Codex 兼容模板](../examples/provider-codex-subscription.toml)，显式选择
`codex_subscription` 并保留 `https://chatgpt.com/backend-api/codex` 地址。
它与上述 SIWC 以及两种 API Key 配置互斥。请使用独立的私有 `auth_store`，
不要与 SIWC 共用；原有 API Key、Qwen、DeepSeek 配置无需修改。

如需声明目录兼容版本，可在 `codex_subscription` 内设置
`catalog_client_version = "major.minor.patch"`。缺省值保持现有 `0.144.0`；
显式值只会同时改变目录请求的 `client_version` 查询参数和 `version` 请求头，
不是已安装 Codex 版本声明，也不保证返回新模型 ID 或账户访问资格。
当前模板显式使用曾在目录对照中验证过的 `0.162.0`，并写出
`supports_reasoning_summary_parameter = true`；不是自动探测或“永远最新”的版本。
目录仍由服务端按账户和兼容版本决定，不能通过配置保证拿到所有模型。

沿用上面的 `auth login/status/models/logout` 命令，将配置路径与 `--provider`
改成新模板中的值。Echidna 自行完成浏览器授权，使用自己的令牌存储；不读取
Codex 已有登录。回调使用本机端口 1455，端口占用时使用 1457。
若目录返回 HTTP 401，即使本地状态显示尚未到期，也可显式刷新这份自有授权：

```sh
echidna --config /absolute/path/codex.toml auth refresh --provider codex
```

此命令仅刷新 Codex 订阅凭据，返回本地状态，不打开浏览器或重发目录/模型请求。
刷新成功后再显式执行选择命令；若刷新被永久拒绝，需要重新登录。
`status` 只报告本地记录，不保证服务端仍接受授权。SIWC 和 API Key 保持原有流程。

`auth models` / `auth select-model` 也支持 API Key 或 `credential_ref` 的流式
Responses 和 Chat Completions 服务。命令从所选 Provider 的 `base_url` 请求 `/models`，
将下面的配置路径和 `--provider` 换成自己的值即可。登录、状态、刷新、退出仍仅用于订阅。
可用交互选择器查看目录、选择模型与推理强度，并保存到当前配置：

```sh
echidna --config /absolute/path/codex.toml auth select-model --provider codex
```

若目录声明了模型能力，选型时加 `--apply-capabilities` 同步实际提供的窗口等信息：

```sh
echidna --config /absolute/path/codex.toml auth select-model --provider codex --apply-capabilities
```

目录可能没有能力字段时，可使用 `--apply-available-capabilities`：只导入
同一次目录查询中明确提供的字段，未提供的能力保留原配置。
目录也可以通过 `context_length` 和 `architecture.input_modalities` 声明窗口与输入类型。

只换模型 ID 不会自动修改 `context_window`；模板默认按272,000规划，支持1M时需明确配置或导入。
没有可导入窗口时，按该服务明确给出的容量填写，不要按模型名猜。

也可指定目录返回的模型和该模型支持的强度：

```sh
echidna --config /absolute/path/codex.toml auth select-model --provider codex \
  --model gpt-6-astra --reasoning-effort xhigh
```

执行强度支持目录声明的有效字符串，包括未来新增的值；交互选择以当前模型目录为准。
API Key 目录未声明强度时，可明确输入 `--reasoning-effort` 或在选择器中输入强度，
程序会提示支持情况未知，服务端仍可能拒绝该值；已声明强度时只接受目录内的值。
直接配置的 `reasoning_effort` 接受 1–64 个 ASCII 字母、数字、下划线或连字符。
省略强度时使用服务端默认行为；显式 `none` 是不同的请求值，不等于省略。
保存会为该 Provider 复制独立能力映射，保留其他模型、注释和凭据。
配置锁协调同时运行的 Echidna 选择命令；保存期间请勿用其他编辑器同时修改该配置。
加上 `--apply-capabilities` 可同时导入该模型目录中存在的默认上下文窗口、文本/图像
输入能力及摘要参数支持声明。缺失字段或未知窗口（包括 `null`）保留当前配置；`max_context_window` 仅展示为
元数据，不会代替默认窗口。导入仍需通过现有配置和输出预算校验，失败不覆盖原文件。
不加此选项保持原有选择行为；工具等其余能力仍须显式核实，不按模型名推断。
仅含模型 ID 的 API Key 目录保留原能力映射，使用 `--apply-capabilities` 会明确失败而不保存。
API Key 目录可导入实际声明的 `context_window`、`input_modalities`；服务端的
`max_output_tokens` 和其他协议能力不会变成当前配置的输出预算或 Responses 能力。
`doctor` 可离线查看生效的强度，下一次启动 `chat` 使用保存的设置。
该兼容链路依据固定版本 Codex 源码实现，实际账号和服务端支持须通过实测确认。
失败不会切换模型、付费 API 或自动重跑工具。

Codex 链路默认请求服务端可用的推理摘要，在 stderr 上标注 `reasoning summary`，包括 release
构建。这是提供方返回的摘要，不是完整内部推理；摘要为空时不会补造内容。摘要不进入
对话正文，也不替代加密续接。推理强度与摘要展示独立，设置 `high` 不保证返回摘要。
若服务端不接受摘要参数，可在 `codex_subscription` 中显式设置
`supports_reasoning_summary_parameter = false`；省略或设为 `true` 保持默认请求。

### 单个多模态模型

使用 [多模态模板](../examples/provider-multimodal.toml)，由同一个主模型处理文本、工具调用和图像。
其 `[capability_mappings.primary-v1]` 声明 `image_input = true`，组合配置为：

```toml
[agent_profiles.default]
primary = "primary"
vision_mode = "primary_direct"
generation = 1
```

只需设置主模型密钥，无需额外配置视觉 Provider。

### 文本与视觉模型分开配置

使用 [双模型模板](../examples/provider-text-vision.toml)，分别填写 `[providers.primary]`
和 `[providers.vision]` 的 `base_url`、`model`、`credential_ref` 与 `capability_mapping`。
两个模型可以使用不同服务，各自声明上下文窗口和能力。关键组合配置为：

```toml
[agent_profiles.default]
primary = "primary"
vision = "vision"
vision_mode = "secondary_tool"
generation = 1
```

主模型负责推理与工具调用；视觉模型负责图像分析，将观察结果交给主模型。
两者仍在同一个 AgentLoop 中协作。主模型必须支持文本输入、流式输出和工具调用；
视觉模型必须支持文本与图像输入、流式输出和结构化输出，不要求工具调用能力。

`vision_mode = "auto"` 也是可选项：根据**声明的能力**优先使用主模型的图像能力，
否则使用已配置的视觉模型；两者都不支持时拒绝图像输入。它不会探测模型能力，也不是失败后的自动切换。

能力声明需要匹配实际服务；设置 `image_input = true` 不会让纯文本模型具备图像能力。
`context_window` 分别填写各模型的真实窗口；`[runtime].model_request_limit_per_turn`
默认为 `0`，表示每轮请求次数不限。设为 `1..=10000` 时，主模型与视觉模型共享该上限。
不限请求仍记录真实尝试次数，且不改变上下文容量、取消、
超时和单次请求的重试上限。

在实验分支中，可以在主模型实际引用的能力映射下选择压缩方式。以下示例使用
`primary-v1`，请在已有表内增加字段。省略时继续使用原有的结构化摘要。

```toml
[capability_mappings.primary-v1]
compaction_mode = "text"
```

`text` 适合通过 Chat Completions 接入的 DeepSeek。仅当 Responses 服务明确支持
`compaction_trigger` 并返回压缩项时才选 `provider`。
参见[压缩模式、费用与恢复限制](runtime.md#实验性的压缩模式)。

上下文额度可在同一配置中按比例分配。`_bps` 使用基点：**100 = 1%，10000 = 100%**。
未填写的字段采用默认策略。输出/工具预留按声明窗口计算，普通内容额度按扣除预留后的
可用输入计算；诊断任务/交接摘录的分母则是诊断池。显式输出要求仍优先。
内容字节额度沿用当前估算换算，完整输入须通过实际序列化预检，不代表服务端精确分词。

```toml
[runtime.context_budget]
output_reserve_bps = 1250       # 窗口的12.5%
tool_loop_reserve_bps = 1250    # 窗口的12.5%
# compaction_input_bps = 4200   # 可选，仅限制压缩请求的估算输入占窗口的比例
pressure_bps = 8000            # 可用输入的80%时评估自动压缩
target_bps = 5000              # 压缩后优先目标50%，保留必需数据
summary_bps = 200              # v6 摘要 Narrative JSON 额度2%
diagnostic_bps = 200           # RSI诊断独立额度2%，不与摘要调参联动
diagnostic_task_bps = 313      # 任务摘录占诊断额度3.13%，可按任务调整
diagnostic_handoff_bps = 313   # 上一交接摘录占诊断额度3.13%
tool_output_bps = 3200         # 每个内置工具的预览额度32%
core_memory_bps = 1600         # Core工具内容额度16%
state_section_bps = 10         # 每个状态节0.1%
continuation_field_bps = 40
continuation_goal_part_bps = 16
readback_default_bps = 100     # 精确回读默认1%
readback_max_bps = 400         # 精确回读最大4%
compaction_reference_items = 64  # 每类引用数量上限，单位：项
max_core_file_bytes = 524288     # Core存储上限，单位：字节，可显式调整
# max_content_bytes = 1048576    # 可选的绝对内容上限；未设置时仅按比例
```

高压力自动压缩默认开启，使用额外模型请求。可在 `[runtime]` 中设置 `auto_compact = false` 关闭压力触发。原任务、图片和
当前完整工具批次不会为达到软目标被静默删掉。超预算的合法会话可在显式恢复后执行
`/context`、`/compact` 或 `/exit`；恢复和压缩不会自动执行旧任务或重放工具。
无工具的压缩采样只释放工具循环预留，仍保留输出/推理空间，并计入共享请求预算。
v6 的机器来源与保护引用单独验真，完整模型输入仍须通过硬预算预检；历史摘要的字节额度含义保持。

在 Chat 中用 `/image PATH` 选择本地图片。可重复输入该命令；图片按输入顺序排队，下一条普通任务会将整队图片作为同一 Turn 的初始上下文。`primary_direct` 会将每张图片交给主模型，`secondary_tool` 会为每张图片单独保留观察后再请求主模型。后续图片的准备失败、取消或耗尽本轮请求预算时，已保留的图片事实不会丢失，但该任务和队列中的图片不会提交给主模型。队列只存在于当前 Chat 进程；重新启动或 `/resume` 不会自动重放图片处理。

## 3. 建立研究项目

```sh
mkdir -p ../echidna-research
cd ../echidna-research

"$ECHIDNA_BIN" init
"$ECHIDNA_BIN" --config "$HOME/.config/echidna/provider.toml" doctor
"$ECHIDNA_BIN" --config "$HOME/.config/echidna/provider.toml" chat
```

`doctor` 在本地检查配置，不读取环境变量密钥、不发送模型请求，也不验证密钥有效性或远端服务可达性；
进入 `chat` 提交任务后才使用所配置的模型。

在独立研究目录启动：工具使用当前用户权限执行，当前没有内置沙箱或执行确认层。
