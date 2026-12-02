# M0 计划：TomatoRouter 支撑 Agent 接入

- 状态：**已实施（M0.1–M0.4 完成，M0.5 待 Desk 侧回执）**
- 创建日期：2026-12-01
- 版本：v1.1-plan（v1.0-plan 为初稿；v1.1 回写实施结果与两处实现细化）
- 上游依据：
  - `TomatoDesk/docs/design/agent-integration.md`（产品与架构规范，本文不改判据）
  - `TomatoDesk/docs/execution-plans/2026-12-01-agent-chat.md`（跨仓里程碑定义，M0 = Router 改造）
- 本文范围：只覆盖 M0 在 Tomato-Router 仓库内的落地，不覆盖 Desk 与 TomatoAgent 侧任务。
- 实施记录见 §12；任务状态见各节表格的「状态」列。

## 0. 结论摘要

1. **M0 的交付物是一个「可被托管、可被附着、可被三个 harness 共用」的 Router**，不是「把 chat 入口加上」。缺了生命周期能力，Desk 就只能二选一：独占子进程（Desk 退出即断 Codex Desktop）或留孤儿进程占住 8787。这两条路都不可接受，所以 chat 入口与生命周期必须同批交付。
2. **chat 入口采用「Responses 中间表示」而非按上游分路**（决策 D1）。chat 请求翻译成 Responses 请求，复用现有三条上游路径、严格优先级、队列、熔断与首事件判定，再把 Responses SSE 翻译回 `chat.completion.chunk`。代价是多一次 JSON 重排，收益是**不复制网关状态机**。
3. 由此得到一个重要简化：**`gateway.rs` 的首事件判定零改动**。跨仓执行计划 M0 第 1 条「首事件判定要改」在 D1 下不再成立，本文据此更正。
4. **`/healthz` 已经是 JSON**，缺的只有 `features`、`pid`、`instance_id` 三个字段。跨仓执行计划里「`/healthz` 直接升级为 JSON」的表述与现状不符，实际工作量远小于描述。
5. 发现一个跨仓计划未列出的缺口：**`--check` 当前会走 `validate_runtime()`，上游密钥不在子进程环境里就直接失败**。Desk 的表单保存闸依赖这个命令，必须先把它拆成「结构校验 / 运行时校验」两段并给出机器可读输出，否则 M2 的保存闸建不起来。
6. 单人串行约 5.5–6.5 人日；两人并行关键路径约 3.5–4 人日。关键路径是 chat 入口，不是生命周期。

## 1. 目标与范围

### 1.1 M0 目标

M0 结束时，Router 满足三条可验证的性质：

| # | 性质 | 验证方式 |
| - | ---- | -------- |
| G1 | 对 harness 同时提供 `POST /v1/responses` 与 `POST /v1/chat/completions` 两个入口，共用同一套 provider 链、队列、熔断与故障转移 | 三条上游 `wire_api` 各跑一条 chat 入口用例，降级行为与 Responses 入口一致 |
| G2 | 作为独立常驻服务可被外部管理：能识别重复实例、能被优雅关停、能绑定父进程、能热重载配置 | 重复启动退出码 3；`/admin/shutdown` 等在途流结束；`--parent-pid` 父进程消失后自退；`/admin/reload` 不断流 |
| G3 | 对外契约稳定到足以让 Desk 照着写代码：`/healthz` 字段、`--check` 输出形状、错误码语义 | 冻结 F3；Desk 侧按字段样例实现探测与保存闸，不需要再问 Router 侧 |

### 1.2 范围内

- chat completions 入口（请求翻译、响应翻译、路由装配、非流式聚合）。
- 生命周期五件套：单实例标识、友好退出、优雅关停、父进程绑定、配置重载。
- `/healthz` 元信息补齐与版本号提升。
- `--check` 契约化（结构/运行时分离 + JSON 输出 + 退出码表）。
- 测试、文档、release 产物。

### 1.3 范围外（明确不做）

| 不做 | 归属 |
| ---- | ---- |
| Desk 侧托管/附着判定、`router.toml` 投影、配置表单 | M2 |
| `tomato-router.exe` 进 Desk 安装包、`bundle.resources` 声明 | M5 |
| TUI 的等价配置编辑界面、配置版本历史 | 规范 §5.4 已明确不做 |
| chat 入口的「按上游直通」优化 | 观察 R1 实测延迟后再定，见风险 R-2 |
| 通用 MCP 客户端、账号体系、多租户 | v1.0.0 不做 |
| 写入型配置 API（`POST /admin/config`） | 不在规范内，表单走文件 + `--check` + `reload` |

### 1.4 出口判据（M0 完成的定义）

全部满足才算 M0 收尾：

- [x] `cargo fmt --all`、`cargo clippy --all-targets -- -D warnings`、`cargo test` 全绿（63 单测 + 16 集成）。
- [x] `curl -N` 打 `/v1/chat/completions` 收到 `chat.completion.chunk` 流，末帧 `data: [DONE]` 恰好一次。
- [x] 同一模型在 `wire_api = responses / chat / messages` 三种上游下，chat 入口都能出字并正确降级。
- [x] 第二个实例启动：退出码 `3`，stderr 打印「already running on :18787 (pid N, instance …)」。
- [x] `/admin/shutdown` 后在途流正常收尾，进程在 drain 超时内退出（实测 202 → stopped，退出码 0）。
- [x] `/admin/reload` 改 provider 优先级后立即生效，进行中的流不中断。
- [x] Codex Desktop 的 8787 实例全程未被影响（开发与测试全程使用 18787）。
- [ ] F3 冻结物（`/healthz` 字段样例 + `--check` JSON 样例 + 错误码表）已交给 Desk 侧 —— 样例已产出，待回执。
- [x] README、`docs/architecture.md`、`docs/configuration.md`、`config/tomato.example.toml`、当天开发日志同步。

## 2. 对规范的关键判读

### 2.1 判读一：chat 入口走统一中间表示（决策 D1）

规范 §5.2-A 只说了「请求侧新增 chat→responses 翻译，响应侧复用现有 SSE 反向翻译」，跨仓计划第 1 条则列了「上游 chat 直接透传 / 上游 responses / 上游 messages」三条路。两种说法不一致，必须先定。

现状决定了选哪条：

| 方案 | 实现量 | 故障转移 | 风险 |
| ---- | ------ | -------- | ---- |
| **A. 统一中间表示**（选定） | 1 个入站翻译 + 1 个出站翻译 | 完全复用 `gateway::execute` | 往返丢字段 |
| B. 按上游分路 | 3 个请求构造 + 3 个响应翻译 + 分路判定 | 需要在 `gateway.rs` 内按入口类型分支，或复制状态机 | 两套降级逻辑必然漂移 |

`gateway.rs` 的 234 行里，严格优先级、`begin_attempt`、信号量准入、`QueueError` 分类、`should_failover` 判定、`adapter_json_skips` 兜底，全部围绕「一个 Responses 形状的请求 + 一个 Responses 形状的响应」写成。方案 B 等于把这套逻辑按 wire_api 再写两遍。

选 A。落地形态：

```
POST /v1/chat/completions
  → protocol::chat_ingress::to_responses_request()   chat 请求 → Responses 请求
  → gateway::execute()                               现有链路，零改动
  → protocol::chat_egress::ChatStream                Responses SSE → chat.completion.chunk
```

**A 方案下的已知代价**，必须在实现时显式处理，不能默认「应该没问题」：

| 代价 | 处理 |
| ---- | ---- |
| chat 独有字段在往返中丢失（`n`、`logprobs`、`seed`、`presence_penalty`、`frequency_penalty`、`user`） | 白名单透传；不支持的直接 `400 unsupported_parameter`，不静默丢弃 |
| 多一次 JSON 重排带来延迟 | 实测首字延迟，见 R-2；不预先优化 |
| 上游是 `wire_api = chat` 时，chat 请求会被翻译成 Responses 再翻回 chat | 语义等价性由 R5.2 的帧序列断言兜住 |

### 2.2 判读二：首事件判定不需要改

跨仓计划第 1 条要求「`gateway.rs` 的首事件判定要按入口类型分支」。在 D1 下不成立：内部永远是 Responses 事件流，`response.created` 仍是提交点，chat 的首帧 `role` delta 是**翻译层**产物，发生在提交点之后。

这带来一个必须遵守的约束：**chat 入口不得在翻译层提前向客户端发任何字节**。翻译层只能在上游已提交后开始输出，否则「没开始」与「中途断」的区分会失效，规范 §3.2 第 3 条就破了。

### 2.3 判读三：`/healthz` 已是 JSON，只缺三个字段

现状（`src/server.rs:136`）已返回：

```json
{"status":"ok","service":"tomato-router","version":"0.1.0",
 "providers":3,"uptime_seconds":42,"requests_total":7}
```

需要补的是 `features: ["responses","chat"]`、`pid`、`instance_id`，并把 `version` 提到 `0.2.0`。`status`/`service`/`version` 三个字段是 Desk 判定「这是不是 Router」的依据，不能改名。

### 2.4 判读四：`--check` 有一个会挡住 Desk 的缺口

`Config::load()` → `validate()` → `validate_structure()` + `validate_runtime()`，而 `validate_runtime()` 会遍历 `provider_env_status()`，任一 provider 的 `api_key_env` 在环境里不存在就 `bail!`。

Desk 的保存闸是「生成临时 TOML → `tomato-router.exe --config <tmp> --check` → 通过才落盘」。在表单保存这个瞬间，上游密钥未必在 Desk 的进程环境里（规范 §5.7：密钥在 Credential Manager，只在 spawn Router 时注入）。结果就是**合法配置被报成非法**，用户看到「provider primary: env PRIMARY_API_KEY is not set」，而问题根本不在他填的表单里。

处理：把校验拆两段，`--check` 默认仍做完整校验（保持 README 行为不变），新增 `--structure-only` 与 `--check-json`。详见 R4。

### 2.5 判读五：reload 的原子性要落在单个 `ArcSwap<Runtime>`

跨仓计划写的是「`AppState` 用 `ArcSwap` 持有」。若 `config`、`providers`、`router`、`api_keys` 各自一个 `ArcSwap`，一次 reload 会产生**撕裂读**：请求拿到了新 `router`、旧 `providers`，`chain_for` 返回的 provider id 在旧注册表里查不到，直接 500。

正确形态是把四者打成一个不可变快照，一个 `ArcSwap` 持有：

```rust
pub struct Runtime {
    pub config: Arc<Config>,
    pub providers: Arc<ProviderRegistry>,
    pub router: Arc<ModelRouter>,
    pub api_keys: Arc<Vec<String>>,
}

pub struct AppState {
    runtime: ArcSwap<Runtime>,
    pub metrics: Arc<Metrics>,      // 不随 reload 重置
    pub started_at: SystemTime,     // 不随 reload 重置
    pub instance_id: String,
    pub config_path: PathBuf,       // reload 需要知道读哪个文件
}
```

每个请求入口 `let rt = state.runtime.load_full();` 取一次，全程只用 `rt`。`arc-swap` 已在 `Cargo.toml` 里声明但当前未使用，不需要新增依赖。

## 3. 任务拆解

估时为单人投入的粗略值，仅用于排序与分工，不作为承诺。

### R0 · 基线与准备（0.5 人日）

| 编号 | 任务 | 交付物 | 验收 |
| ---- | ---- | ------ | ---- |
| R0.1 | 记录基线：`cargo test` 6 个用例、release 产物 9.4MB、8787 上 Codex Desktop 的实例 `pid` | 基线记录进开发日志 | 后续回归有对照 |
| R0.2 | 开发期端口隔离：手工验证一律用 `--listen 127.0.0.1:18787` | 约定写入本文 R5.3 | 开发全程不碰 8787 |
| R0.3 | `src/server.rs` 的 `build_app` 拆成 `v1_routes()` / `admin_routes()` / `lifecycle_routes()` 三个函数 | 结构重构，行为不变 | `cargo test` 仍全绿 |

R0.3 不是洁癖：R1 与 R2 都要改 `build_app`，不先拆开，两人并行必然在同一段代码上打架。

### R1 · chat completions 入口（2–2.5 人日，关键路径）

| 编号 | 任务 | 文件 | 要点 |
| ---- | ---- | ---- | ---- |
| R1.1 | chat → Responses 请求翻译 | 新增 `src/protocol/chat_ingress.rs` | 见下 |
| R1.2 | Responses SSE → chat SSE 翻译 | 新增 `src/protocol/chat_egress.rs` | 见下 |
| R1.3 | 路由注册与装配 | `src/server.rs`、`src/gateway.rs` | 见下 |
| R1.4 | 非流式聚合（P1，可降级） | `src/protocol/chat_egress.rs` | 内部仍流式，聚合成单个 `chat.completion` |

**R1.1 翻译规则**

| chat 输入 | Responses 输出 |
| --------- | -------------- |
| `messages[role=system\|developer].content` | 依序拼进 `instructions` |
| `messages[role=user]` | `input[] = {role:"user", content:[{type:"input_text",text}]}` |
| `messages[role=assistant].content` | `input[] = {role:"assistant", content:[{type:"output_text",text}]}` |
| `messages[role=assistant].tool_calls[]` | `input[] = {type:"function_call", call_id, name, arguments}` |
| `messages[role=tool]` | `input[] = {type:"function_call_output", call_id, output}` |
| `tools[type=function]` | Responses function tool，名字映射复用 `protocol::tools::ToolRoutes` |
| `tool_choice` | `auto`/`none`/`required`/`{type:function,name}` 平移 |
| `max_tokens` / `max_completion_tokens` | `max_output_tokens` |
| `temperature` / `top_p` / `stop` / `parallel_tool_calls` | 同名平移 |
| `response_format.type=json_schema` | `text.format` |
| `stream` | 内部恒置 `true`，原值另存，决定出站编码 |
| 缺失项 | 恒补 `store:false`，并拒绝 `previous_response_id`（无状态约束） |

必须显式拒绝而非静默处理的两类：

- `content` 里的 `image_url` / `input_audio`：v1.0.0 不做图片与语音输入（规范 §1.3），返回 `400 unsupported_content`。
- 白名单外参数（`n>1`、`logprobs`、`seed`、`presence_penalty`、`frequency_penalty`、`user`）：返回 `400 unsupported_parameter`，`param` 字段填字段名。静默丢弃会让 OpenCode 这类客户端以为参数生效。

**R1.2 事件映射**

| Responses 事件 | chat 输出 |
| ------------- | --------- |
| `response.created` | 首帧 `{delta:{role:"assistant",content:""}}`，记录 `id`/`model`/`created` |
| `response.output_text.delta` | `{delta:{content:<delta>}}` |
| `response.reasoning_summary_text.delta` | `{delta:{reasoning_content:<delta>}}`，字段名可配，默认 `reasoning_content` |
| `response.output_item.added`（`type=function_call`） | `{delta:{tool_calls:[{index,id,type:"function",function:{name,arguments:""}}]}}` |
| `response.function_call_arguments.delta` | `{delta:{tool_calls:[{index,function:{arguments:<delta>}}]}}` |
| `response.completed` | `finish_reason` + 可选 `usage` 帧 + `data: [DONE]` |
| `response.failed` / `error` | 已输出过字节 → `{error:{...}}` 后 `[DONE]`；未输出 → 由 `gateway.rs` 返回的非 2xx JSON 直接透出 |

`finish_reason` 判定顺序：出现过 tool_call → `tool_calls`；`incomplete` 且原因为 `max_output_tokens` → `length`；内容策略拒绝 → `content_filter`；其余 → `stop`。

`tool_calls[].index` 必须稳定——这是 OpenAI 兼容客户端拼装工具参数的唯一依据，错一次就是参数拼坏。

> **实现细化（v1.1）**：不使用上游 `output_index` 的原始值，而是按 `output_index` 首次出现顺序分配 0,1,2… 的稠密下标。原因：`output_index` 同时统计文本 item，当回复以正文开头时第一个工具会拿到 `index=1`，而 OpenAI 客户端把 `index` 当数组下标用，会产生空洞。稠密映射既稳定又符合客户端预期。见 `src/protocol/chat_egress.rs` 的 `assign_index`。

**R1.3 装配约束**

- 路由进 `protected` 层，与 `/v1/responses` 共用鉴权中间件与 `DefaultBodyLimit`。
- `gateway.rs` 只增加 `execute_chat_ingress()` 薄封装，**不改 `execute()` 内部**。理由：`execute()` 是 Codex Desktop 正在走的生产路径，M0 期间对它做任何结构改动都是在给 Desktop 制造回归面。
- 错误响应无需新写：`GatewayError::into_response()` 已是 `{"error":{message,type,param,code}}`，与 OpenAI 兼容，chat 客户端可直接消费。
- 出站用 `axum::response::sse::Sse` 或直接构造 `text/event-stream`，与现有 `upstream/responses.rs` 的写法保持一致，避免两套 SSE 编码风格。

**R1.4 非流式聚合**

`stream:false` 的 chat 请求在内部仍走流式（现有 chat/messages 适配器只支持流式，见 README「已知限制」），由聚合器拼出单个 `chat.completion` 对象返回。约 120 行，收益是**去掉 chat 入口的流式限制**，让普通 OpenAI SDK 也能调。

若 M0 时间紧张，降级方案：`stream:false` 返回 `400 unsupported_parameter`（`param: "stream"`），并在 README 已知限制里写明。**不允许**默认按流式返回给一个要 JSON 的客户端。

### R2 · 生命周期五件套（1.5–2 人日）

| 编号 | 任务 | 文件 | 要点 |
| ---- | ---- | ---- | ---- |
| R2.1 | 单实例标识 | `src/state.rs`、`src/server.rs` | `instance_id` 用 `uuid::Uuid::new_v4()`（依赖已有），启动生成一次 |
| R2.2 | 友好退出 | `src/main.rs` | `AddrInUse` → 探测 `/healthz` → 退出码 3 |
| R2.3 | 优雅关停 | `src/server.rs`、`src/main.rs` | `POST /admin/shutdown` + drain 超时 |
| R2.4 | 父进程绑定 | `src/main.rs`、`Cargo.toml` | `--parent-pid <pid>`，2s 轮询 |
| R2.5 | 配置重载 | `src/state.rs`、`src/server.rs` | 单 `ArcSwap<Runtime>`，见 §2.5 |

**R2.2 细节**

`bind()` 返回 `AddrInUse` 时：取配置里的端口（`0.0.0.0:8787` 也探测 `127.0.0.1:8787`），带 500ms 超时 `GET /healthz`；`service == "tomato-router"` 则 stderr 打印「已有实例运行于 :8787（pid 1234，instance 7f3a…）」并 `exit(3)`；否则按原错误返回（`exit(1)`）。`main()` 改为返回 `ExitCode`。

**R2.3 细节**

- 校验：`require_auth = true` 时校验 Bearer token；无论开关，都要求连接来源是 loopback（需要 `axum::serve(...).into_make_service_with_connect_info::<SocketAddr>()`）。仅靠 `require_auth` 不够——规范要求「受本地 token 保护」，而默认配置里它是关闭的。
- 实现：`tokio::sync::watch` 通道 + `select!` 与 `ctrl_c` 合并，复用 `server::serve` 已有的 `with_graceful_shutdown`。TUI 的 `supervisor.rs` 已经用 oneshot + drain timeout 做过同样的事，语义对齐即可。
- 顺序：先回 `202 {"status":"draining"}`，再触发关停，避免客户端拿到连接被掐断。
- drain 超时：新增 `server.shutdown_grace_ms`，默认 `10000`，`0` 表示不等待。规范只写「等在途流结束或超时」，10s 是按「一次正常回答的收尾时间」取的；5s 对长回答偏紧。

**R2.4 细节**

- Windows：`OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION)` + `WaitForSingleObject(2000)`。`Cargo.toml` 的 `windows-sys` features 需补 `Win32_System_Threading` 与 `Win32_Foundation`。
- Unix：`kill(pid, 0)`，`ESRCH` 视为已退出。
- 父进程消失 → 走 R2.3 的优雅关停路径，不是硬退。
- 只在参数存在时启用；Desk 仅在**托管**模式传，附着模式不传（否则用户手动起的实例会被 Desk 带走）。
- `OpenProcess` 失败（权限不足/进程已退）时：打 `warn` 并停用该功能，**不退出**。误杀用户实例的代价远高于留一个孤儿。

**R2.5 细节**

- `POST /admin/reload`：重读 `config_path` → `Config::load()` → 构建新 `Runtime` → `runtime.store(Arc::new(new))`。
- 失败保留旧 `Runtime`，返回 `400` + Router 原始报错（Desk 要展示这条原文，见跨仓计划 M2 第 12 条）。
- 成功返回 `200` + 摘要：provider 数量、route 数量、listen 是否变化。
- **已知副作用**：重建 `ProviderRegistry` 会丢掉熔断计数与信号量状态。进行中的请求持有旧 `Arc<Provider>`，会正常跑完，但新注册表里那个 provider 的熔断计数从 0 开始。接受，写入 `docs/architecture.md`。`listen` 变化不生效（端口已绑定），返回里显式标注 `listen_changed: true` 提示需重启。

### R3 · 元信息与版本契约（0.5 人日）

| 编号 | 任务 | 验收 |
| ---- | ---- | ---- |
| R3.1 | `/healthz` 补 `features`、`pid`、`instance_id`；保留现有全部字段 | 字段样例见 §6.1 |
| R3.2 | `Cargo.toml` 版本 `0.1.0` → `0.2.0` | `/healthz` 与 `/admin/status` 的 `version` 同步 |
| R3.3 | `GET /` 的 `endpoints` 补 chat 入口与 admin 路由 | 与实际路由一致 |

`features` 数组是 Desk 判「网关版本过老」的唯一依据（规范 §3.3）。数组按固定顺序输出 `["responses","chat"]`，便于字符串比对。

### R4 · `--check` 契约化（0.5 人日）

| 编号 | 任务 | 要点 |
| ---- | ---- | ---- |
| R4.1 | 新增 `--structure-only` | 只跑 `validate_structure()`，不碰环境变量 |
| R4.2 | 新增 `--check-json` | 输出 `{"ok":bool,"stage":"structure\|runtime","errors":[{"code","message","provider"?}]}` |
| R4.3 | 固化退出码 | `0` 通过；`1` 配置非法；`2` 用法错误；`3` 已有实例（仅启动路径） |
| R4.4 | 默认 `--check` 行为不变 | 仍是结构 + 运行时，README 不需改语义 |

`errors[].code` 用稳定的短标识（`invalid_base_url`、`unknown_provider_ref`、`missing_api_key_env`…），Desk 侧可以据此做本地化文案，同时保留 `message` 作为原文展示。

### R5 · 测试（1 人日，与 R1/R2 交织进行）

| 编号 | 用例 | 断言 |
| ---- | ---- | ---- |
| R5.1 | `chat_ingress` 翻译单测 | messages/tool_calls/tool 回填顺序；参数映射；拒绝 `image_url`；拒绝白名单外参数 |
| R5.2 | `chat_egress` 帧序列单测 | 首帧 `role`；文本 delta 拼接等于原文；`tool_calls[].index` 稳定；`finish_reason` 四分支；`[DONE]` 恰好一次 |
| R5.3 | 三条上游路径集成 | 复用 `tests/gateway.rs` 现有 `chat_mock` / `responses_mock` / `messages_mock`，各加一条 chat 入口用例 |
| R5.4 | 降级一致性 | chat 入口下 provider 1 失败 → 落到 provider 2，客户端只看到一次连续流 |
| R5.5 | 生命周期集成 | 端口冲突退出码 3；`/admin/shutdown` drain；`/admin/reload` 后新链生效且旧流不断 |
| R5.6 | 回归 | 现有 6 个用例全绿；Codex Desktop 手工验证 |

R5.5 需要固定端口，用 `127.0.0.1:18787` 起子进程跑，不碰 8787。

### R6 · 文档与产物（0.5 人日）

| 编号 | 任务 |
| ---- | ---- |
| R6.1 | `README.md`：API 表加 chat 入口与两个 admin 路由；已知限制更新（chat 入口流式限制，或 R1.4 落地后删除该条） |
| R6.2 | `docs/architecture.md`：新增「Chat 入口（入站翻译）」一节，含 D1 决策与 §2.2 的约束；新增「生命周期与配置重载」一节，含熔断状态重置的副作用 |
| R6.3 | `docs/configuration.md`：`server.shutdown_grace_ms`；`--check` 三个新开关与退出码表 |
| R6.4 | `config/tomato.example.toml`：同步 `shutdown_grace_ms` 与注释 |
| R6.5 | `Cargo.toml`：加 `[profile.release] strip = "symbols"`、`lto = "thin"`、`codegen-units = 1`，记录体积变化（基线 9.4MB） |
| R6.6 | `docs/devlog/2026-12-01.md`：按 AGENTS.md 规范记录 |

## 4. 依赖与前置条件

| # | 前置项 | 类型 | 当前状态 | 不满足的后果 | 处理 |
| - | ------ | ---- | -------- | ------------ | ---- |
| P1 | 跨仓里程碑定义（M0 = Router 改造） | 契约 | 已有 | 范围漂移 | 以 `2026-12-01-agent-chat.md` 为准 |
| P2 | 规范 §5.2 A/B/C 与 §3.2 两条入口约束 | 契约 | 已有 | 翻译层提前发字节会破坏「没开始/中途断」的区分 | 写进 R1.3 的验收 |
| P3 | Desk 侧确认 `/healthz` 字段与 `--check` JSON 形状 | 跨仓对齐 | **待确认** | F3 冻结后返工 | R3/R4 完成后立即发字段样例，Desk 侧 1 天内回执 |
| P4 | 8787 上 Codex Desktop 的现有实例 | 环境 | 运行中 | 重启即打断用户 | 开发全程用 18787；仅收口时短暂切换并复测 |
| P5 | 可用的真实上游（responses / chat / messages 各一） | 环境 | `config/tomato.toml` 已配，密钥在环境变量 | 只能跑 mock，无法验证真实协议差异 | mock 覆盖帧序列，真实上游只跑冒烟 |
| P6 | `windows-sys` 追加 features | 代码 | 仅 `Win32_Storage_FileSystem` | R2.4 编不过 | R2.4 一并改 `Cargo.toml` |
| P7 | `arc-swap` | 代码 | 已声明未使用 | 无 | 无需新增依赖 |
| P8 | Desk 侧 M1 完成时间 | 排期 | 未定 | M0 收尾晚于 M1 会阻塞 M2 | 见 §5：M0 目标是在 M1 结束前收尾 |

P3 是唯一的外部阻塞项，且它不阻塞 R1/R2 开工——R3/R4 产出的样例本身就是对齐材料。

## 5. 里程碑与时间顺序

### 5.1 依赖关系

```
R0 基线/拆路由 ──┬──→ R3 元信息 ──→ R4 --check ──→ F3 冻结候选
                 │                                      │
                 ├──→ R1 chat 入口（关键路径）───────────┤
                 │                                      ├──→ R6 文档/产物 ──→ F3 冻结
                 └──→ R2 生命周期 ──────────────────────┘
```

R1 与 R2 可并行，前提是 R0.3 已把 `build_app` 拆成三个函数：R1 只动 `v1_routes()` + 新模块，R2 只动 `admin_routes()` / `lifecycle_routes()` + `state.rs` / `main.rs`。

### 5.2 阶段与退出条件

| 阶段 | 内容 | 依赖 | 退出条件 | 单人估时 | 两人估时 |
| ---- | ---- | ---- | -------- | -------- | -------- |
| M0.1 | R0 + R3 + R4 | 无 | `/healthz` 样例与 `--check --check-json` 样例可交付；Desk 侧可据此写探测 | 1 人日 | 0.5 人日 |
| M0.2 | R1.1–R1.3 + R5.1–R5.4 | M0.1（路由拆分） | 三条上游路径 chat 入口全部出字，帧序列断言通过 | 2.5 人日 | 1.5 人日 |
| M0.3 | R2.1–R2.5 + R5.5 | M0.1（路由拆分） | 五件套逐项验收，可与 M0.2 并行 | 2 人日 | 1 人日 |
| M0.4 | R1.4 + R6 + 回归 | M0.2、M0.3 | 出口判据 §1.4 全绿 | 1 人日 | 1 人日 |
| M0.5 | F3 冻结与交接 | M0.4 | Desk 侧回执确认字段与错误码 | 0.5 人日 | 0.5 人日 |

**关键路径是 M0.1 → M0.2 → M0.4 → M0.5**。M0.3 有 1 人日余量，可以吸收 R2.4（Windows 进程 API）的不确定性。

### 5.3 时间顺序上的两条硬约束

1. **R3 必须在 R1 之前**：`instance_id` 要在 `AppState` 里，而 R2.5 会重写 `AppState`。先加字段再改结构，比反过来省一次返工。
2. **R4 必须在 M2 之前**，不必在 M0 内最早：Desk 的保存闸是 M2 的活，但 `--check` 的 JSON 形状属于 F3 冻结物，晚于 M0 冻结就要走双端同改。

## 6. 冻结物（F3）

### 6.1 `/healthz` 字段样例

```json
{
  "status": "ok",
  "service": "tomato-router",
  "version": "0.2.0",
  "features": ["responses", "chat"],
  "pid": 1234,
  "instance_id": "7f3a1c2e-...",
  "providers": 3,
  "uptime_seconds": 42,
  "requests_total": 7
}
```

> 实现说明：`serde_json` 未开启 `preserve_order`，实际响应里键按字母序排列（`features` 在前，`status` 在后）。JSON 对象无序，字段名与取值以本表为准，解析方不得依赖顺序。实测样例：
>
> ```json
> {"features":["responses","chat"],"instance_id":"1aaa020c-...","pid":29768,"providers":1,"requests_total":0,"service":"tomato-router","status":"ok","uptime_seconds":3,"version":"0.2.0"}
> ```

判定顺序（Desk 侧按此实现）：`service == "tomato-router"` → 是 Router；`features` 含 `chat` → 版本够新；否则提示「网关版本过老，请升级」。

### 6.2 `--check` JSON 样例

```json
{"ok": false, "stage": "structure",
 "errors": [{"code": "invalid_base_url", "provider": "primary",
             "message": "provider `primary`: invalid base_url"}]}
```

> 实现说明：同样按字母序输出，实测为
> `{"errors":[{"code":"missing_api_key_env","message":"provider \`primary\`: PRIMARY_API_KEY is missing","provider":"primary"}],"ok":false,"stage":"runtime"}`。
> 结构校验通过但密钥缺失时 `stage = "runtime"`；TOML 解析失败时 `stage = "structure"`、`code = "invalid_toml"`。

### 6.3 错误码表（chat 入口新增）

| `code` | HTTP | 含义 |
| ------ | ---- | ---- |
| `unsupported_parameter` | 400 | 白名单外参数，`param` 给出字段名 |
| `unsupported_content` | 400 | 图片/音频输入，v1.0.0 不支持 |
| `invalid_request` | 400 | 已有，messages 结构非法 |
| 其余 | — | 复用 `GatewayError` 现有语义（401/403/404/429/5xx 与降级规则不变） |

## 7. 资源与分工

| 角色 | 职责 | 投入 | 主要交接物 |
| ---- | ---- | ---- | ---------- |
| A · 网关翻译 | R1.1、R1.2、R1.4、R5.1–R5.4 | 2.5–3 人日 | `chat_ingress.rs`、`chat_egress.rs`、帧序列测试 |
| B · 进程与生命周期 | R2.1–R2.5、R5.5 | 2 人日 | `state.rs`、`main.rs`、admin 路由 |
| C · 契约与发布 | R0、R3、R4、R6 | 1.5 人日 | F3 冻结物、文档、release 产物 |
| D · Desk 侧接口人 | 确认 §6 冻结物、回执 | 0.5 人日（异步） | 字段与错误码确认 |

两人配置：A 全程在关键路径，B 兼 C（R3/R4 与生命周期同属「服务形态」，认知负担一致）。单人配置：严格按 M0.1 → M0.2 → M0.3 → M0.4 串行，先做 R3/R4（半天，先解冻 Desk 侧），再做 R1。

## 8. 风险与应对

| # | 风险 | 影响 | 应对 |
| - | ---- | ---- | ---- |
| R-1 | 往返翻译丢字段，客户端以为参数生效 | 行为与预期不符，难排查 | 白名单 + `400 unsupported_parameter`，不静默丢弃；R5.1 逐字段断言 |
| R-2 | 双翻译增加首字延迟 | 聊天观感变差 | 实测 chat 入口与 Responses 入口的首字延迟差；差值 > 30ms 再评估「按上游直通」优化，M0 不预先做 |
| R-3 | 翻译层提前发字节，破坏「没开始/中途断」 | 客户端无法判断能否重试 | §2.2 写进代码注释与 R1.3 验收；R5.4 覆盖 |
| R-4 | reload 撕裂读 | 500，且只在 reload 瞬间出现，极难复现 | 单 `ArcSwap<Runtime>`，请求入口一次 `load_full()` |
| R-5 | reload 丢熔断计数 | reload 后短时间重试已坏 provider | 接受并写入文档；`/admin/reload` 返回摘要里标注 `breakers_reset: true` |
| R-6 | `--parent-pid` 误杀用户手动实例 | 用户实例被带走，Codex Desktop 断流 | 仅托管模式传参；`OpenProcess` 失败时停用功能而非退出；附着模式强制不传 |
| R-7 | `/admin/shutdown` 无鉴权被本机进程滥用 | 服务被随意停 | loopback peer 校验 + `require_auth` 时校验 token |
| R-8 | 开发期重启打断 8787 上的 Desktop | 用户工作中断 | 全程 18787；收口时一次性切换并复测 |
| R-9 | Windows 进程存活检测的 PID 复用 | 误判父进程仍在 | 2s 轮询 + 父进程退出即自退；PID 复用窗口极短，接受并记录 |
| R-10 | 非流式聚合内存 | 大回复占内存 | 聚合 buffer 设 8MB 上限，超限返回 `400 payload_too_large` |
| R-11 | F3 冻结后 Desk 按错误契约开发 | 双端返工 | 冻结前先给样例 JSON；冻结后改动走「双端同改」 |
| R-12 | `Cargo.toml` release profile 改动影响 CI 构建时长 | 发布变慢 | 单独提交，记录构建耗时；只加 `strip` + `lto=thin`，不上 `fat` |

三个主动取舍：

1. **不做 chat 直通优化**（R-2）——省一次重排的收益，换不回复制一套状态机的成本。
2. **不做 `POST /admin/config`**——配置写入走「文件 + `--check` + `reload`」，与 Desk 的表单闸同一条路径，避免出现两套写入语义。
3. **不接受 reload 保熔断状态**——保状态需要把 provider 实例与配置解耦，收益（reload 后 30s 内少试一次坏 provider）远小于复杂度。

## 9. 与规范中 Router 相关部分的对应落实

### 9.1 规范 §5.2 改造清单

| 规范条目 | 本计划任务 | 落实要点 | 验收 |
| -------- | ---------- | -------- | ---- |
| A · chat 入口 | R1.1–R1.4 | 统一中间表示（D1）；请求侧 chat→Responses，响应侧 Responses SSE→chat SSE | R5.1–R5.4 |
| B-1 · 单实例标识 | R2.1、R3.1 | 端口绑定即锁（已有）；`/healthz` 返回 `pid` + `instance_id` | R5.5 |
| B-2 · 友好退出 | R2.2 | `AddrInUse` → 探测 → 退出码 `3` + stderr 提示 | R5.5 |
| B-3 · 优雅关停 | R2.3 | `POST /admin/shutdown`，loopback + token 双校验，drain 超时 `shutdown_grace_ms` | R5.5 |
| B-4 · 父进程绑定 | R2.4 | `--parent-pid`，仅托管模式使用，2s 轮询 | R5.5 + 手工 |
| B-5 · 配置重载 | R2.5 | `POST /admin/reload`，单 `ArcSwap<Runtime>`，失败保留旧状态 | R5.5 |
| C · 元信息 | R3.1–R3.3 | `version`/`features`/`pid`/`instance_id`/`uptime` | §6.1 样例 |

### 9.2 规范 §3.2 对 harness 的三条硬约束

| 约束 | 本计划如何保证 |
| ---- | -------------- |
| Router 无状态，`previous_response_id` 一律拒绝 | R1.1 在翻译层就拒绝（`gateway.rs` 已有同名检查，两层都拦，防止翻译层漏构造出该字段） |
| 上游为 chat/messages 时丢弃原生工具，函数工具与自定义工具会翻译 | 现有 `upstream/chat.rs`、`upstream/messages.rs` 已实现，M0 不改；chat 入口只产生 function tool，天然落在可翻译范围内 |
| 流一旦开始输出，失败不再降级 | 由 `gateway.rs` 提交点机制保证；R1.3 要求翻译层不提前发字节，R-3 覆盖 |

### 9.3 规范 §3.3 版本与兼容检查点

| 检查点 | 本计划任务 |
| ------ | ---------- |
| `/healthz` 返回 `version` 与 `features: ["responses","chat"]`；缺 `chat` 报「网关版本过老」 | R3.1、R3.2、§6.1 |
| 配置投影启动校验；字段失效报「配置不兼容」 | Desk 侧（M2）；Router 侧提供 `--check` 稳定错误码（R4） |

### 9.4 规范 §5.3 / §5.5 / §5.7 对 Router 的隐含要求

| 规范条目 | 对 Router 的要求 | 本计划 |
| -------- | ---------------- | ------ |
| §5.3 托管/附着判定 | 附着模式下 Desk 只读 `/v1/models` 与 `/admin/status`，不重启 | `/admin/status` 保持只读、无副作用；R2.3 的 shutdown 只在显式调用时触发 |
| §5.3 托管模式 Desk 退出不关停 | Router 必须能在父进程消失后**继续运行**，除非显式 `--parent-pid` | R2.4 默认不启用父进程绑定，只有传参才生效 |
| §5.4 保存闸 | `--check` 可被外部调用，失败要给原始报错 | R4.2、R4.3 |
| §5.5 端口策略 | 8787 优先；仅被非 Router 占用时退随机端口，且要能区分 | R2.2 的探测逻辑同时给出「是 Router」与「不是 Router」两种明确结论 |
| §5.7 密钥不可复用 | 附着模式读不出上游密钥，配置导入只导地址与映射 | Router 不提供密钥读取接口；`/admin/status` 的 `auth` 只给 `ok` 与 `detail`，不含密钥值（现状已如此，M0 不得扩大） |

### 9.5 跨仓执行计划 M0 第 1–4 条的更正与细化

| 原条目 | 处理 |
| ------ | ---- |
| 1. chat 入口「上游 chat 直接透传」 | **改为统一中间表示**（D1）。理由见 §2.1 |
| 1. 「首事件判定要改」 | **不成立**，`gateway.rs` 零改动。约束改为「翻译层不得提前发字节」（§2.2） |
| 1. 新增 `src/gateway/chat_ingress.rs` | 调整为 `src/protocol/chat_ingress.rs` + `src/protocol/chat_egress.rs`。`gateway.rs` 是单文件模块不是目录，且翻译属于 protocol 层，不属于 gateway 层 |
| 2. `AppState` 用 `ArcSwap` 持有 | 细化为单 `ArcSwap<Runtime>`，防撕裂读（§2.5） |
| 2. shutdown「5s 超时」 | 改为 `server.shutdown_grace_ms`，默认 10000。5s 对长回答偏紧 |
| 3. 「`/healthz` 直接升级为 JSON」 | **已是 JSON**，只补三个字段（§2.3） |
| 3. 「老客户端按纯文本解析会失败」 | 不成立，现状已是 JSON，无兼容性风险 |
| 4. 测试 | 补充：三条上游路径的集成用例、降级一致性、生命周期集成；复用 `tests/gateway.rs` 现有 mock |
| 未列 | 新增 R4（`--check` 契约化），M2 保存闸的前置 |

## 10. 验收清单

- [ ] G1：两个入口共用一套链与降级逻辑，三条上游路径均有 chat 入口用例。
- [ ] G2：五件套逐项验收通过。
- [ ] G3：§6 冻结物交付并获 Desk 侧回执。
- [ ] 出口判据 §1.4 全绿。
- [ ] 跨仓计划的三条负向用例中与 Router 相关的两条：关掉 Router 后工作站其他功能仍可用（Desk 侧验证）、上游密钥改错后错误可读（Router 侧保证错误透出）。

## 11. 变更控制

- F3 冻结（§6）后，`/healthz` 字段、`--check` JSON 形状、错误码表的改动走「双端同改」，不接受 Router 单侧先改。
- 本文与 `TomatoDesk/docs/design/agent-integration.md` 冲突时，以规范为准，并回头改本文。
- 实施中的偏差（例如 R1.4 降级、R2.5 退回「无活跃流时重启」）必须当天写入 `docs/devlog/YYYY-MM-DD.md`，并同步本文对应任务的状态。

## 12. 实施记录

### 12.1 任务状态

| 编号 | 任务 | 状态 | 落点 |
| ---- | ---- | ---- | ---- |
| R0.1 | 基线记录 | 完成 | 基线 47 单测 + 6 集成、release 9.4MB；见 `docs/devlog/2026-12-01.md` |
| R0.2 | 开发期端口隔离 | 完成 | 手工验证与集成测试全部用 `127.0.0.1:18787` |
| R0.3 | `build_app` 拆三组路由 | 完成 | `src/server.rs`：`v1_routes` / `admin_routes` / `lifecycle_routes` |
| R1.1 | chat → Responses 请求翻译 | 完成 | `src/protocol/chat_ingress.rs` |
| R1.2 | Responses SSE → chat SSE | 完成 | `src/protocol/chat_egress.rs` |
| R1.3 | 路由注册与装配 | 完成 | `server.rs` 的 `chat_completions`；`gateway::execute_chat_ingress` |
| R1.4 | 非流式聚合 | 完成（未降级） | `chat_egress::aggregate_response`，8MB 上限 |
| R2.1 | 单实例标识 | 完成 | `AppState::instance_id`，`/healthz` 暴露 |
| R2.2 | 友好退出 | 完成 | `server::probe_existing` + `main` 退出码 3 |
| R2.3 | 优雅关停 | 完成 | `POST /admin/shutdown` + `server.shutdown_grace_ms` |
| R2.4 | 父进程绑定 | 完成 | `--parent-pid`，Windows/Unix 双实现 |
| R2.5 | 配置重载 | 完成 | 单 `ArcSwap<Runtime>`，`POST /admin/reload` |
| R3.1–R3.3 | 元信息与版本 | 完成 | `features`/`pid`/`instance_id`；`0.2.0`；`GET /` 补路由 |
| R4.1–R4.4 | `--check` 契约化 | 完成 | `--structure-only`、`--check-json`、退出码表 |
| R5.1–R5.2 | 翻译层单测 | 完成 | `chat_ingress` 6 例、`chat_egress` 6 例 |
| R5.3 | 三条上游路径集成 | 完成 | `tests/gateway.rs` 三条 chat 入口用例 |
| R5.4 | 降级一致性 | 完成 | `chat_entry_fails_over_without_visible_seam` |
| R5.5 | 生命周期集成 | 完成 | shutdown / reload 成功与失败 / 端口冲突退出码 3 |
| R5.6 | 回归 | 完成 | 原 6 个集成用例全绿；fmt/clippy 干净 |
| R6.1–R6.6 | 文档与产物 | 完成 | README / architecture / configuration / example.toml / release profile / devlog |

### 12.2 实施中的偏差与决策

| 编号 | 事项 | 决策 | 理由 |
| ---- | ---- | ---- | ---- |
| D2 | `tool_calls[].index` | 改为稠密映射，不直接用 `output_index` | `output_index` 含文本 item，会留空洞；客户端把 `index` 当数组下标 |
| D3 | 上游只给终态事件时 chat 客户端收到空正文 | 在 `response.completed` 回放 `response.output` 为 delta 帧 | 原生 Responses 上游返回 JSON 时，网关合成的 SSE 只有 `created` + `completed`；没有回放就是空消息 |
| D4 | reload 后 `/admin/status` 的 `listen` | 新快照保留实际绑定的 `listen`，用 `listen_changed: true` 提示重启 | 端口未重绑，报告新值会让状态接口说谎 |
| D5 | `/admin/shutdown` 的响应与触发顺序 | 构造完 202 响应后立即触发，不加人为延时 | graceful shutdown 会等待本次请求的连接关闭，202 一定先送达 |
| D6 | 日志输出流 | `tracing_subscriber` 改为写 stderr | 保证 `--check-json` 的 stdout 只有 JSON，可被外部直接解析 |
| D7 | R1.4 是否降级 | 不降级，直接实现聚合 | 约 120 行，换掉 chat 入口的流式限制，普通 OpenAI SDK 可直接调用 |
| D8 | Unix 父进程检测 | 新增 unix-only 依赖 `libc`，用 `kill(pid, 0)`；`EPERM` 视为存活 | 无零依赖的等价实现；Windows 路径不受影响 |
| D9 | 校验实现 | `validate_structure`/`validate_runtime` 改为基于 `structure_issues()`/`runtime_issues()` 列表 | 需要稳定错误码与多错误上报；`validate()` 的失败语义（首个问题 + 原文）保持不变 |
| D10 | `Shutdown::trigger` | 用 `watch::Sender::send_replace` 而不是 `send` | `send` 在没有 receiver 时不更新值，启动早期触发会丢失 |
| D11 | `AppState::new` 签名 | 增加 `config_path` 参数；测试传 `""`，reload 时拒绝 | reload 需要知道读哪个文件 |
| D12 | 版本与产物 | `0.2.0`；release 加 `strip`/`lto=thin`/`codegen-units=1` | 体积 9.4MB → 9.2MB（9,640,448 字节） |
| D13 | 路由拆分后 `/admin/status` 的鉴权 | `admin_routes` 也挂 `require_auth` 中间件 | 拆分前它在受保护组里；若只靠 handler 内的 loopback 校验，会退化成「默认配置下无鉴权可读状态」 |

### 12.3 验证数据

| 项目 | 结果 |
| ---- | ---- |
| `cargo fmt --all` | 无 diff |
| `cargo clippy --all-targets -- -D warnings` | 0 warning |
| `cargo test` | 63 单测 + 16 集成，全部通过 |
| release 体积 | 9,640,448 字节（基线 9.4MB） |
| `--check --structure-only --check-json` | `{"errors":[],"ok":true,"stage":"structure"}`，退出码 0 |
| `--check --check-json`（示例配置，无密钥） | `ok:false`、`stage:"runtime"`、3 条 `missing_api_key_env`，退出码 1 |
| `/healthz` | 含 `features`/`pid`/`instance_id`，`version = 0.2.0` |
| `/admin/reload` | `{"breakers_reset":true,"listen_changed":false,"providers":1,"status":"reloaded"}` |
| `/admin/shutdown` | 202 → 日志 `tomato-router stopped` → 退出码 0 |
| 第二实例 | 退出码 3，stderr 含 `already running` 与端口号 |

### 12.4 遗留项

- M0.5：把 §6 冻结物发给 Desk 侧，等待回执。回执前不要改 `/healthz` 字段名、`--check` JSON 形状或错误码表。
- 真实上游冒烟（responses / chat / messages 各一）需要在有密钥的环境中执行一次；本仓库内以 mock 覆盖帧序列与降级路径。
- `R-2`（双翻译首字延迟）未实测：需要在真实上游上对比 chat 入口与 Responses 入口的首字时间，差值 > 30ms 再评估直通优化。
