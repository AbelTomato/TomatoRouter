# 配置参考

本文列出 `[server]` 字段、`[[providers]]` 的完整字段、鉴权方式、上游协议兼容项，以及 `--check` 的契约。最小可用配置和启动步骤见 [README](../README.md)。

## Server

```toml
[server]
listen = "127.0.0.1:8787"        # 监听地址
require_auth = false             # 是否校验本地 Bearer token
api_keys = []                    # require_auth = true 时至少一个
max_body_bytes = 33554432        # 请求体上限
connect_timeout_ms = 10000       # 连接上游超时
first_byte_timeout_ms = 120000   # 等待上游响应头/首个 SSE 事件的超时
stream_idle_timeout_ms = 300000  # 流式输出中途的空闲超时
shutdown_grace_ms = 10000        # 关停时等待在途流的最长时间；0 = 不等待
log_request_bodies = false       # 记录完整请求体（含 prompt 和源码）
```

`shutdown_grace_ms` 只影响 `POST /admin/shutdown`、Ctrl+C 和 SIGTERM 的收尾行为：`axum::serve` 先停止接受新连接并等待在途请求，超过该值后仍未结束的连接会被丢弃。一次正常长回答的收尾通常需要 5–10 秒，因此默认 10 秒；把它设成 5 秒对长回答偏紧。

## Provider

```toml
[[providers]]
id = "primary"                 # 必填，唯一
name = "Primary relay"         # 可选，展示名
base_url = "https://relay/v1"  # 必填，API 根路径（通常以 /v1 结尾）
wire_api = "responses"         # "responses"、"chat" 或 "messages"（默认 "chat"）
api_key_env = "PRIMARY_KEY"    # 推荐
# api_key = "${PRIMARY_KEY}"   # 也支持环境变量展开
# auth = { type = "none" }

max_concurrency = 4            # 同时进行中的流数量
max_queue = 8                  # 等待队列长度；0 = 不等待
queue_timeout_ms = 800         # 排队最长时间
cooldown_ms = 30000            # 熔断基础冷却时间
failure_threshold = 3          # 连续失败多少次后打开熔断器
retry_after_wait_ms = 1000     # 预留：上游 Retry-After 的处理策略

[providers.models]
"client-model" = "upstream-model"
```

### 鉴权方式

| 配置 | 行为 |
| --- | --- |
| `api_key_env = "NAME"` | 从环境变量读取，默认 `Authorization: Bearer <key>` |
| `api_key = "sk-..."` 或 `api_key = "${NAME}"` | 直接配置或展开环境变量 |
| `auth = { type = "none" }` | 不发送鉴权 |
| `auth = { type = "header", header = "x-api-key", prefix = "" }` | 自定义 header |
| `auth = { type = "query", query_param = "api_key" }` | 查询参数 |

`base_url` 应指向 API 根路径，例如 `https://relay.example.com/v1`。网关会自动拼接 `responses`、`chat/completions` 或 `messages`；Messages 模式也兼容不带 `/v1` 的根路径。

## Chat 上游兼容选项

```toml
[providers.compat]
max_tokens_field = "max_tokens"          # 或 "max_completion_tokens"
supports_stream_options = true
supports_reasoning_effort = false
supports_parallel_tool_calls = true
# reasoning_field = "reasoning_content"
# extra_body = { top_k = 20 }
```

## Messages 上游（Anthropic Claude）

```toml
[[providers]]
id = "claude"
name = "Claude relay"
base_url = "https://relay.example.com/v1"   # 也可只写到域名根路径
wire_api = "messages"
api_key_env = "CLAUDE_API_KEY"

max_concurrency = 2
max_queue = 0
queue_timeout_ms = 800

[providers.auth]
type = "header"
header = "x-api-key"
prefix = ""

[providers.models]
"claude-opus-5-5" = "claude-opus-5-5"

[providers.compat]
thinking = "auto"              # "auto"、"adaptive" 或 "off"
default_max_tokens = 16384     # 请求未带 max_output_tokens 时使用
```

Messages 适配器的行为：

- **鉴权**：Anthropic Messages 使用 `x-api-key`，不是 `Authorization: Bearer`。必须显式配置 `[providers.auth]`，否则网关会按默认 Bearer 方式发送。
- **版本头**：自动补 `anthropic-version: 2023-06-01`；如果在 `[providers.headers]` 中自行设置了该头，则以配置为准。
- **路径**：`base_url` 可以带 `/v1`，也可以只写到域名根路径；适配器会拼出正确的 `/v1/messages`，不会产生 `/v1/v1/messages`。
- **thinking**：默认 `auto`。`reasoning.effort = "none"` 时关闭；其他情况发送 `thinking: { type: "adaptive" }`，并按 `minimal/low → low`、`medium → medium`、`high → high`、`xhigh/max/ultra → max` 映射 `output_config.effort`。`claude-opus-5-5` 不支持 `enabled + budget_tokens`，必须使用 adaptive。
- **reasoning 往返**：上游返回的 thinking 文本和 signature 会被编码进 Responses `reasoning` item 的 `encrypted_content`（base64url）。下一轮请求携带该 item 时，网关解码并还原为原生 `thinking` 块；`redacted_thinking` 也会保留。
- **工具**：函数工具和自定义工具都会转成 Messages `tools`；自定义工具仍使用单 `input` 字符串包装，返回时还原为 `custom_tool_call`。`web_search`、`tool_search` 等原生 Responses 工具会被丢弃。
- **消息重组**：developer/system 消息合并进顶层 `system`；assistant 文本和 `tool_use` 合并到同一条 assistant 消息；`tool_result` 合并到 user 消息。
- **max_tokens**：Anthropic 要求该字段。请求带 `max_output_tokens` 时使用请求值，否则使用 `compat.default_max_tokens`（默认 16384）。

## 配置校验

`--check` 有三段行为，供 CLI 和外部工具（Desk 的配置表单保存闸）共用：

| 命令 | 校验内容 | 是否读环境变量 |
| --- | --- | --- |
| `--check` | 结构 + 运行时（默认，与旧版本一致） | 是 |
| `--check --structure-only` | 只校验结构、引用和数值范围 | 否 |
| `--check --check-json` | 同 `--check`，但输出机器可读 JSON | 是 |
| `--check --structure-only --check-json` | 只校验结构，输出 JSON | 否 |

为什么需要 `--structure-only`：`validate_runtime()` 会遍历 provider 的 `api_key_env`，环境变量不存在就报错。Desk 保存表单时是「生成临时 TOML → `--check` → 通过才落盘」，而上游密钥保存在 Credential Manager，只在 spawn Router 时注入。不带 `--structure-only` 会把合法配置报成非法。

JSON 输出形状（`--check-json`）：

```json
{"ok": false, "stage": "structure",
 "errors": [{"code": "invalid_base_url", "provider": "primary",
             "message": "provider `primary`: invalid base_url"}]}
```

- `stage` 取 `"structure"` 或 `"runtime"`；解析 TOML 失败也归为 `structure`。
- `errors[].code` 是稳定短标识，`message` 是原始英文详情，`provider` 在问题与具体 provider 相关时出现。
- 键按字母序输出（`serde_json` 默认行为），解析方不应依赖顺序。

### 退出码与错误码

| 退出码 | 含义 |
| --- | --- |
| `0` | 校验通过，或进程正常退出 |
| `1` | 配置非法（结构或运行时） |
| `2` | 用法错误（由 clap 产生） |
| `3` | 端口上已有 Router 实例，拒绝重复启动 |

结构类 `code`：

| `code` | 含义 |
| --- | --- |
| `invalid_toml` | TOML 解析失败或文件不可读 |
| `no_providers` | 没有定义任何 provider |
| `empty_provider_id` / `duplicate_provider_id` | provider id 为空或重复 |
| `invalid_base_url` / `invalid_base_url_scheme` / `base_url_has_query` | `base_url` 非法、非 http(s)、带 query/fragment |
| `invalid_max_concurrency` / `invalid_failure_threshold` | 数值必须 > 0 |
| `invalid_extra_body` / `invalid_default_max_tokens` | `compat` 字段非法 |
| `empty_listen` / `invalid_max_body_bytes` / `invalid_first_byte_timeout` / `invalid_stream_idle_timeout` | `[server]` 字段非法 |
| `missing_server_api_keys` / `empty_server_api_key` | `require_auth` 打开但没有可用 key |
| `empty_route_model` / `duplicate_route` / `empty_route_chain` | 路由定义非法 |
| `unknown_provider_ref` | 路由引用了不存在的 provider |

运行时类 `code`：

| `code` | 含义 |
| --- | --- |
| `missing_api_key_env` | `api_key_env` 指向的环境变量未设置或为空 |
| `missing_env_reference` | `api_key = "${NAME}"` 中的变量未设置 |
| `missing_provider_auth` | 启用鉴权但既没有 `api_key` 也没有 `api_key_env` |

## 编辑方式

TUI 可以编辑 provider 的基础字段、鉴权方式、并发/队列/熔断参数和模型映射。`headers`、`query`、`compat`、`retry_after_wait_ms` 等高级字段需要直接编辑配置文件；TUI 保存会重写完整 TOML，不保留注释和未知字段。详见 [tui.md](tui.md#保存和启动语义)。

## 相关文档

- [architecture.md](architecture.md)：请求生命周期、故障转移和协议翻译
- [codex-setup.md](codex-setup.md)：Codex 接入和自动同步
