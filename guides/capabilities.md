# 项目能力画像

使用配套的原生程序和 Web，可以在断网、关闭会话后查看项目保存的观测，判断哪些结论还需要新证据。查询只在本机刷新索引。它不会测试模型、登录账号、修改配置、恢复会话或发起评测。

## 从配置开始

使用[工作台安装器](../README.md#快速开始)安装当前源码，或在原生仓库执行 `cargo build --locked`。在已初始化的项目中运行下列命令，将 `echidna` 和 `provider.toml` 替换为本机的程序及配置路径。

```sh
echidna --config provider.toml capabilities
echidna --config provider.toml capabilities --subject document:A-017
echidna --config provider.toml capabilities --since 2
echidna --config provider.toml capabilities --subject activity:amount --since 2
```

首次读取只需有效的本地配置。总览返回 `scope`、`generation`、`as_of`、`evaluated_at`、`rule_version` 和当前可见的 `subjects`。从总览复制 `subject_id`，就能展开该项的 `evidence`。用 `--since` 对比指定代之后的变化，`0` 包含首次登记。仅查询变化时，总览列表为空。

在普通 Chat 中输入 `/capabilities`、`/capabilities document:A-017` 或 `/capabilities --since 2`。这条本地命令不产生模型回合，也不向上下文塞入目录或证据。单独读取 CLI 和 Web 同样可以使用当前快照。

| 想知道什么 | 看哪里 |
| --- | --- |
| 有哪些资源 | 总览中的模型别名、渠道、业务和文档版本 |
| 现在能否使用 | 对照 `authorization`、`catalog`、`service.last`、`service.current` 和有效期 |
| 已经核实了什么 | 详情中的原件摘要值、字段、位置、依据、引用及更正链 |
| 同条件表现如何 | 业务中的项目统计、可归因模型分组、其他条件和时间范围 |
| 还缺什么 | `unknown` 列出适用的缺项、原因与所需证据 |
| 为什么变了 | `changes` 列出前后结论、差异、时间、原因和已有的来源事件 |

## Command Map 选模

Web 启动 Command Map 后，主控在自己的回合中可为子会话调用以下原生工具。普通 Chat 和执行子会话不提供这些工具。

| 工具 | 用法 |
| --- | --- |
| `model_preflight` | 检查当前或指定模型，返回 `ready`、`change_required` 或 `blocked`，不改配置 |
| `model_recommend` | 按任务要求比较共享连接，最多返回五项，列出限制、缺失信息和匹配的项目实绩 |
| `model_apply` | 对空闲子会话执行检查、配置和实际回读。成功时返回 `applied`，不会发布任务 |

例如，主控可以用 `model_apply({"worker":"reader","input":"image"})` 为截图任务准备当前模型。文本任务用 `input:"text"`。按需提供 `provider`、`model`、`effort`、`min_context` 或独立的 `vision_provider`。采用比较结果时，带上选择以及同一次返回的 `revision` 和 `resourcesRevision`，防止期间的配置变化被覆盖。

可以省略不用的可选参数。如果供应商要求填全字段，将未使用的项设为 `null`。两个版本号须成对提供或同时省略。

工具读取项目和目标子会话的本地证据。订阅状态来自 Echidna 自己的登录记录。支持目录的连接可能发起模型列表请求，不做试推理。明确拒绝、有效限流、凭据受限或不支持所需输入时停止选择。未知授权与未确认服务保留为未知。`applied` 只确认运行中的配置，实际请求和任务验收仍需单独核对。

有可比较的业务时，传 `activity` 指定精确 ID。只有任务模态、来源模型与版本、配置、核验条件和规则相符的记录才参与比较。结果仅带核验正确数、已核验数和总交付数，不返回原件内容。

## 证据边界

- 模型 ID 绑定配置中的 Provider、服务地址、凭据作用域、协议和别名。查询只展示不透明渠道标识。模型画像分开显示映射配置与最近一次完整目录的声明。已有的显式目录操作会更新索引，读取画像不会调用目录。未返回的字段保持未知，分页未完成或目录失败时保留上次完整声明。
- 只有明确的厂商、规范 ID 和实际版本才能绑定公开数据。未核实版本用该渠道内的 `unknown-N` 记录。延迟变化不会改变版本。公开指标可通过本地导出提供，默认 24 小时过期。没有内置联网排行榜。
- 每次已有的请求尝试单独计数，缺失用量保留为空。近期服务状态默认有效 15 分钟。限流只采用明确的恢复时间，未提供时只保留发生记录。旧的成功和失败到期后都回到未确认。无法对应当前渠道的旧审计单列为 `unassigned_audits`，不证明现在的可用性。
- 业务统计按输入条件和规则分组。模型分组额外匹配渠道、版本与配置指纹。没有明确归因的交付仅计入项目。格式通过、独立核对正确和核对覆盖率分别使用有格式结果的数量、已核对数量与全部交付数量作为分母。例如 98/100、15/20、20/100 意味着仍有 80 项未核验，正确数只能限定在 15 至 95，无法给出全量正确率。
- 原件的 SHA-256 改变后，旧字段仅保留在历史中。同一命题的不同核对结果会显示冲突。模型输出、文件存在、格式通过、会话摘要都不会产生核验结论。

## 可选的本地核验导出

在项目控制目录的 `capabilities/sources.json` 放入一个完整的 JSON 导出。新项目使用 `.echidna`，旧项目沿用原控制目录。由项目所有者运行的可信核验器提供这份文件，索引不会替核验器确认内容真假。建议在同一目录写完临时文件后原子重命名，避免读到半份数据。不要在导出里放凭据、对话或原件全文。

以下是虚构样例。将 `scope_id` 换成首次查询返回的 `scope`。原件是 UTF-8 文本，内容为 `Invoice A-017\nTotal CNY 108.00\n`，包括最后一个换行。路径相对项目根，只接受可读的本地普通文件。

```json
{
  "schema_version": 1,
  "scope_id": "replace-with-current-scope",
  "documents": [
    {"id": "A-017", "name": "Invoice A-017", "path": "invoice.txt"}
  ],
  "activities": [
    {
      "id": "amount", "name": "Invoice total", "document": "A-017",
      "field": "total_cny", "modality": "text", "condition": "electronic",
      "output": "Amount and currency", "acceptance": "Match the printed total",
      "rule_version": "v1"
    }
  ],
  "evidence": [
    {
      "event_id": "check-017", "source_ref": "verification/017",
      "observed_at": "2026-12-26T09:00:00+08:00",
      "claim": {
        "kind": "field", "document": "A-017", "field": "total_cny",
        "revision": "4d0e999cd1a798a968644afa9a8092a4ca74d16309f8b191680717f7a40d5c64",
        "location": "page-1/total", "basis": "independent_check", "value": "108.00"
      }
    }
  ]
}
```

每条证据都有稳定的 `event_id`、必要的 `source_ref`、带时区的 `observed_at` 与 `claim`。可选 `valid_until` 表示证据到期时间。索引单独记录入库时间。重复导入相同事件不会增加样本。更正时保留原记录，追加更晚的新事件，用 `supersedes` 指向同一目标的旧事件。撤回字段或样本时设 `basis` 为 `withdrawal` 并指定目标。

| claim.kind | 其他字段 |
| --- | --- |
| field | 见示例。依据还可为 `user_confirmation`、`model_output`、`withdrawal` |
| sample | `activity`、`document`、原件 `revision`、`condition`、`rule_version`、`sample_id`、`basis`。可选布尔值 `schema_valid`、`correct`。模型输出不得自评正确。可选 `attribution` 从实际交付时的 `data.models[].attribution` 复制，含 `model`、`revision`、`config_id` |
| binding | `model` 使用模型的 `subject_id`，`identity` 包含 `vendor`、`canonical_id`、`version` |
| permission | `model` 与布尔值 `allowed`，只说明已有权限事实，不授予使用权 |
| service | `model`、`outcome`，可选 `latency_ms`、`input_tokens`、`output_tokens`。结果可用 `success`、`rate_limited`、`credential_restricted`、`image_rejected`、`failed`、`interrupted`。已有自动观测的请求无需重复导出 |
| public | 完整的 `identity` 和字符串 `metric`、`condition`、`result`。只在身份完全相同时展示，不计入本地样本 |

## 保留和清理

`capabilities/index.sqlite3` 与项目 ID 绑定。在 macOS 和 Linux 上，控制目录及索引须由当前用户所有，索引目录仅所有者可访问。Web 使用本机工作台现有的项目与已应用的会话配置，未连接时使用保存的配置，不能通过查询参数切换项目。真实工作台的画像接口需要启动终端打印的私有链接。该边界依赖本机账户和项目文件权限，不提供同一系统账户内的多人隔离。

来源是完整集合。删除导出项、撤去导出文件或移除原件，会在下次读取时清除有关私有证据和派生历史。已删除的事件 ID 只保留摘要以阻止旧导出重放。删除会话清除它的服务观测，独立文档核验继续保留。重置项目历史会连同导出文件和数据库一起清空，原件及模型配置仍保留。

快照、证据和游标在同一事务提交。发布失败且仍能确认可见范围时，返回带 `stale` 与 `sync_error` 的上次结果，当前状态未知。来源不合法、归属不符或无法确定可见性时显式报错。不要把数据库作为凭据存储、路由配置或原件备份。
