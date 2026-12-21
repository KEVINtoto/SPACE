# M1 实施路线｜将 Agent 桌面与浏览器能力原生合入 SPACE

**状态**　设计提案与实施路线，供拆分 PR 与评审使用。基于 `dev/agentic-tools` 分支当前工作区核对；下文拟新建的 crate、proto、路由与配置均待实施后验证。

**交付目标**　将 `agent-execution/` 中的桌面与浏览器执行栈直接融合进 SPACE 单一 Cargo/Bazel 工作区，合并为唯一的 Guest 非特权守护进程 `space-guest` 与唯一的 SPACE 原生调用链路，并彻底移除 `agent-execution/`。在更新后的 `agent-sandbox` Firecracker 模板上，调用方通过 SPACE 原生接口完成 Computer 观察与严格点击、Browser 导航/截图/点击，在多副本、断线重试与挂起恢复下保证最多执行一次副作用；证据不足时返回 `OUTCOME_UNKNOWN` 并隔离桌面，阻止重复派发。

**合入原则**　不兼容也不并行维护旧 `agent-execution` Gateway、SQLite、HTTP 891/892、命令桥接或双模板变体。代码融入后只保留一套原生流程：
- 仅保留两条 SPACE 自身底线：(1) Guest 能力按连接协商，普通非桌面 Linux 镜像默认拒绝 UI 操作；(2) 新增原生 HTTP 路由按 SPACE 惯例标记为 `IncubatingHidden`，保持公共 [初始 OpenAPI 兼容基线](../crates/l40_api/control/plane/src/routes/public_docs/compatibility/initial_openapi_baseline.json) 冻结不变。
- 已有全套 X11/CDP 执行引擎代码在第一阶段一次性迁入 SPACE，M1 对外协议与 API 先交付最小闭环（Computer `observe` + 严格 `click`；Browser 默认隔离上下文 `navigate` + `screenshot` + `click`），已迁入的其余 X11/CDP 动作留作 M2 在同一单流上逐批开放。

**当前工作区已有起点**　本地未提交改动已包含：
- [platform.proto](../proto/spaced/platform/v1/platform.proto) 新增 `GUEST_OPERATION_OBSERVE = 10` 与 `GUEST_OPERATION_ACTION = 11`（保留复用）。
- [routes.rs](../crates/l20_domain/public/api/src/routes.rs) 新增 `TOOL_CALL_COMPUTER` 与 `TOOL_CALL_BROWSER` 两条声明（保留并在本路线中补齐查询/取消路由及隐藏门禁适配）。
- [actions.rs](../agent-execution/crates/guest-ctl/src/service/actions.rs) 新增只读 `Actions::lookup` 与 `ReceiptLookup`（M1.0 直接迁入新 crate）。
- [frame/tests.rs](../agent-execution/crates/computerd/src/frame/tests.rs) 有未完成的 `raw_png_matches_legacy_encoding` 草稿（M1.0 迁移时直接改为新 crate 中的原始 PNG 编码单测）。

---

## 1. 代码收敛与目标架构

### 1.1 `agent-execution/` 资产去向清单

第一步（M1.0）即将可复用引擎与桌面配置迁入 SPACE 分层目录，同时删除整个 `agent-execution/` 子工作区，后续全部研发与 CI 仅在根工作区进行。

| 原 `agent-execution/` 模块 | 处理方式 | 目标归属（SPACE 根工作区） |
| --- | --- | --- |
| `crates/computerd`（X11/XTest、剪贴板、帧围栏、PNG 编码） | 迁入并去除 HTTP :892 与 `guest.token`，保留完整后端实现 | `crates/l40_api/agent/ui/guest`（`computer` 模块） |
| `crates/browserd`（Rust CDP 客户端、会话/下载/存储态、出口代理 :893） | 迁入并去除 HTTP :891 与 `guest.token`，改用 `pplx_space_net_common::NetworkPolicy` | `crates/l40_api/agent/ui/guest`（`browser`、`egress_proxy` 模块） |
| `crates/guest-ctl/src/service/actions.rs`（`Actions`、`StoredReceipt`、`lookup`） | 迁入为进程内统一动作注册表（脱离 HTTP 响应体缓存） | `crates/l40_api/agent/ui/guest`（`actions` 模块） |
| `crates/protocol`（`FrameToken`、动作类型、限额校验） | 领域类型按 SPACE 分层重构迁入；旧 Gateway 信封与 `run_code`/`workspace` 类型废弃 | `crates/l20_domain/agent/ui/model` |
| `docker/agent-sandbox-dev/guest/*`（三 UID 隔离、`init.sh`、`install.sh`、`launch`、`agent-sandbox.nft`、`chromium-policy.json`） | 迁入并原地适配 `space-guest`（移除 891/892 与 `agent-guest-ctl`） | `templates/firecracker/recipes/agent-sandbox/` |
| `docker/agent-sandbox-dev/Dockerfile` 与 `tests/docker_e2e` 桌面夹具 | 精简为无 KVM 环境的 `space-guest` 私有 UDS 桌面测试夹具 | `crates/l40_api/agent/ui/guest/docker/` 与集成测试 |
| `crates/gateway/src/bin/publish_template.rs` | 改写为根工作区打包提交工具（打包 `space-guest` + `agent-sandbox/` 资产） | `crates/tools/agent/sandbox/template`（或后续合入 `space-admin-cli`） |
| `crates/gateway`（`run_code`、`workspaces`、本地 `artifacts`、SQLite、`MCP`、`export-schemas`） | **直接废弃删除** | 无（命令与文件继续走 SPACE 原生 `commands` / `files:*`） |
| `crates/space-client`、`crates/mock-space`、`crates/guest-ctl`（CLI 命令桥与 spool）、`schemas/` | **直接废弃删除** | 无（SPACE 内部直接 gRPC 调用，测试使用 SPACE 自身测试替身） |

### 1.2 单流端到端调用链

```text
调用方 ── HTTPS ──► Data Plane ── 内部 gRPC (NativeAgentToolAccessApi) ──► API ── agent-ui-store ──► PostgreSQL
                       │                                                    鉴权、幂等预留、桌面锁、派发许可、回执
                       │ WorkerApi + 短期 Ed25519 工具许可
                       ▼
                    node-api ── UDS ──► sbx-mgr ── UDS ──► spaced-host
                                                              │ vsock (Host CID + 按连接能力协商)
                                                              ▼
                                                       spaced (root)
                                                              │ 单条私有 UDS (SO_PEERCRED: root ↔ agentui)
                                                              ▼
                                                       space-guest (agentui)
                                                        ├─ 进程内共享桌面锁 + 统一 Actions 表 + 单一 boot_id
                                                        ├─ Computer 引擎 ─► X11 / XTest (:99)
                                                        ├─ Browser 引擎  ─► CDP (127.0.0.1:9222) ─► Chromium (agentbrowser)
                                                        └─ EgressProxy   ─► 127.0.0.1:893 (pplx_space_net_common::NetworkPolicy)
```

PNG 观察与截图数据沿原连接按块流式返回调用方；控制面与 PostgreSQL 只保存有界元数据和脱敏回执，不落盘图片、输入文本、凭据或完整 URL。

### 1.3 Guest 四层特权隔离与 `space-guest` 单进程优势

保留 Guest 内 `root`（`spaced`）、`agentui`（`space-guest`）、`agentbrowser`（Xvfb / openbox / Chromium）、`user`（普通命令沙箱用户）四层隔离，`spaced`（root）不引入任何 X11、CDP 或 HTTP 代理依赖，普通非桌面镜像体积零增长。

将原 `browserd` 与 `computerd` 合并为单个非特权守护进程 **`space-guest`** 后，单流架构直接消除以下复杂度：
- **无 HTTP 891/892 与 `guest.token`**：`space-guest` 仅监听私有 UDS `/run/agentui/agent-ui.sock`（`/run/agentui` 目录由 `init.sh` 创建，两端强制校验 `SO_PEERCRED`：`spaced` 仅连 `agentui`，`space-guest` 仅接受 `root`）。`user` 与 `agentbrowser` 无法访问该 socket。
- **无跨进程文件锁与跨服务死锁**：Computer、Browser 与策略更新在 `space-guest` 进程内共享一把异步桌面互斥锁（`tokio::sync::Mutex`）、单一 `boot_id` 与单一 `Actions` 回执注册表。查询回执与取消操作走独立锁顺序，不被耗时动作阻塞。
- **零开销出口策略一致性**：Chromium 继续通过 `--proxy-server=http://127.0.0.1:893` 出网，并由 `agent-sandbox.nft` 强制阻止 `agentbrowser` 直连外部或非授权本地端口（`agent-sandbox.nft` 删除 891/892 规则，仅保留 `:9222` 与 `:893`；保留 `ip_unprivileged_port_start=1024` 与 `space-guest` 的 `cap_net_bind_service` 防止普通 `user` 抢占 `:893`）。Computer 与 Browser 执行输入前直接在进程内读取同一份 `EgressProxy` 已确认生效的 `policy_version`。

### 1.4 M1 范围边界与 M2 演进界限

- **M1 开放动作（外部协议与 API）**：
  - Computer：`observe`（只读单帧 PNG）、严格帧校验的 `click`（仅约定的按键与边界内坐标，强制 `expected_frame_id` 与 `expected_desktop_generation`）。
  - Browser：默认隔离上下文下的 `navigate`（经 `127.0.0.1:893` 出口策略校验）、`screenshot`（复用单帧 PNG 流）、`click`（限定长度的 selector 点击）。
  - 调用管理：`GET /tool-calls/{call_id}` 查询与 `POST /tool-calls/{call_id}:cancel` 取消。
- **M1 生命周期前置**：要求目标沙箱处于运行中（`running`）。沙箱暂停、停止或挂起时返回明确的可解释错误码，由调用方先通过现有生命周期接口恢复；恢复后控制面推进持久 `desktop_generation` 并失效旧帧与旧许可。
- **M2 延后项（同一单流上增量扩展）**：
  - 逐批为已迁入 `space-guest` 的其余 X11 动作（移动、双击、拖拽、键盘输入、剪贴板、smart/none 帧围栏、多帧捕获模式）与 CDP 动作（多上下文/多标签、`type`/`select`/`press`/`scroll`/`evaluate`/`snapshot`/下载/StorageState）补充强类型 proto `oneof` 与 HTTP schema。
  - 若需要无新请求时的后台自动收敛，在 [cluster-controller 协调器](../crates/l40_api/cluster/controller/server/src/reconcilers.rs) 新增限速巡检（复用同一组 store 条件更新，默认关闭）。
  - 若需支持自动唤醒（auto-wake），须在唤醒后重新鉴权、获取新路由并核查未决调用。

---

## 2. SPACE 分层 Crate 布局与 `archcheck` 约束

所有新增 crate 严格遵守 [crates/AGENTS.md](../crates/AGENTS.md) 命名、目录路径、单向依赖与 [ARCHITECTURE.toml](../ARCHITECTURE.toml) 规则（`cargo arch` 必须全绿），同步维护根目录 `Cargo.toml`、`Cargo.lock` 与各目录 `BUILD.bazel`。

| 层级 | Crate 路径 | 包名 / 产物 | 职责与边界约束 |
| --- | --- | --- | --- |
| `l20_domain` | `crates/l20_domain/agent/ui/model` | `pplx-space-agent-ui-model` | 纯领域类型：不可混用的 `CallId`/`ActionId`/`DesktopGeneration`/`FrameToken`、写调用状态机与合法转换、请求规范化与带密钥版本指纹、输入限额与校验。**零 I/O**（不依赖 `tokio`/`axum`/`reqwest` 等 `domain_fences`）；数据库编解码仅通过可选 `sqlx` feature 依赖 `pplx-space-sql-codec` |
| `l20_domain` | `crates/l20_domain/spaced/guest/protocol`（既有） | `pplx-space-spaced-guest-protocol` | 新增 `proto/spaced/operations/v1/agent_ui.proto` 并在同编译组生成，直接由 `spaced`、`space-guest`、`spaced-host` 共享，**不再存在跨工作区重复生成**；新增纯函数帧流校验器 `ui_frame.rs` |
| `l30_storage` | `crates/l30_storage/agent/ui/store` | `pplx-space-agent-ui-store` | 持有 PostgreSQL `agent_tool_calls` 与 `agent_ui_gates` 两张表；在 `Cargo.toml` 声明 `[package.metadata.space.state]`，在 `ARCHITECTURE.toml` `[rules.layers.store_users]` 限定仅授权 `pplx-space-control-plane` 使用；按 [db/README.md](../db/README.md) 新增 UTC 时间戳迁移文件 |
| `l40_api` | `crates/l40_api/agent/ui/guest` | `pplx-space-agent-ui-guest` | `space-guest` 服务库：包含 `actions` 注册表、`computer`（X11/XTest/帧围栏/原始 PNG 编码）、`browser`（CDP 引擎/默认隔离上下文）、`egress_proxy`（直接消费 `pplx_space_net_common::NetworkPolicy`）及私有 UDS gRPC 服务端（`SO_PEERCRED`、进程内共享桌面锁） |
| `l40_api` | `crates/l40_api/native/agent/tools` | `pplx-space-native-agent-tools` | 参照 [native/files](../crates/l40_api/native/files) 模式：供控制面与数据面共享的 HTTP 请求/响应模型、Ed25519 短期工具许可签发与验签、帧流校验消费、Worker gRPC 转发封装与错误映射 |
| `l40_api` | 既有服务 crate 原地扩展 | `spaced-guest-server`、`spaced-host-server`、`sbx-mgr`、`node-api-server`、`control-plane`、`data-plane-server` | 补齐 vsock/UDS 转发、连接能力协商、路由围栏、隐藏路由鉴权、状态机驱动与挂起/恢复屏障 |
| `l50_app` | `crates/l50_app/agent/ui/svc` | `pplx-space-agent-ui-svc`（二进制名 **`space-guest`**） | 极薄 `main`：解析运行参数、校验初始化标记、初始化日志并调用 `pplx_space_agent_ui_guest::run` |
| `tools` | `crates/tools/agent/sandbox/template` | `pplx-space-agent-sandbox-template` | 仅用于模板构建与发布：确定性打包 `space-guest` 二进制与 `templates/firecracker/recipes/agent-sandbox/` 资产并提交 Admin API 构建任务（不进入任何生产服务依赖图） |

---

## 3. 接口契约、身份约束与写调用状态机

### 3.1 原生 HTTP 接口（统一单入口）

在 [crates/l20_domain/public/api/src/routes.rs](../crates/l20_domain/public/api/src/routes.rs) 注册 4 条路由，全部标记为 `IncubatingHidden`，路径前缀均为 `/v1/sandboxes/{sandbox_id}`，沿用原生认证、[owner_scope](../crates/l40_api/control/plane/src/routes/public/owner_scope.rs)、限流与错误封装。

> **实现注意（`hidden_operations.rs` 门禁适配）**：当前 [hidden_operations.rs](../crates/l40_api/control/plane/src/routes/public/hidden_operations.rs) 内的 `route_gates_marking` 断言不允许 `NativeSurface::DataPlane` 路由标记 `IncubatingHidden`（因为控制面路由器不直接挂载数据面路由）。本路线须将该检查扩展为“显式经控制面内部 `NativeAgentToolAccessApi` 鉴权的数据面隐藏路由”，并补充单测证明：未开通隐藏路由的组织访问 `tools:computer` / `tools:browser` 时，数据面返回与控制面一致的 `404 route not found` 且不会读取请求体或接触节点。

| 相对路径 | 承载方 | 最小请求 | 正常与重复请求语义 |
| --- | --- | --- | --- |
| `POST /tools:computer` | Data Plane | `observe`；或 `click`（要求 `Idempotency-Key`、`expected_frame_id`、`expected_desktop_generation`、坐标、按键） | `observe` 流式返回 `image/png`；`click` 返回调用摘要 JSON |
| `POST /tools:browser` | Data Plane | `screenshot`；或 `navigate`（要求 `Idempotency-Key`、`url`）；或 `click`（要求 `Idempotency-Key`、`selector`、`expected_desktop_generation`） | `screenshot` 流式返回 `image/png`；写操作返回调用摘要 JSON |
| `GET /tool-calls/{call_id}` | API | 校验有效主体、组织及沙箱归属 | 返回持久化状态、错误码及脱敏结果字段；未授权/跨租户不暴露调用是否存在 |
| `POST /tool-calls/{call_id}:cancel` | API | 对原调用申请取消 | 幂等返回当前状态；受理取消不代表已发生的副作用消失 |

**响应与错误约束**
- **只读观察/截图**：每次抓取当前画面，无后台重放。响应返回 `Content-Type: image/png`、`Content-Length`、`Content-Digest`、`Space-Frame-Id`、`Space-Desktop-Generation`、`Space-Frame-Width`、`Space-Frame-Height`、`Cache-Control: no-store`。首字节发出后若发生中断，直接中止流，不得改写状态码或拼接 JSON。
- **写操作**：终态返回 HTTP 200，已受理仍在核对或异步收尾返回 HTTP 202 并附 `Location` 查询路径。同键异参、帧过时（`STALE_FRAME`）、桌面占用、出口策略拦截、结果未知（`OUTCOME_UNKNOWN`，`retryable: false`）均映射到原生结构化错误码。
- **能力拒绝**：非桌面模板或 Guest 未声明能力时，Host 返回 `guest_capability_unsupported`（`FailedPrecondition`）；仅当对端不认识 RPC 时返回 `Unimplemented`。传输失败或超时严禁自动重试写动作。

**请求与未知回执响应样例**

```json
// POST /v1/sandboxes/{sandbox_id}/tools:computer
// Headers: Authorization: Bearer <token>, Idempotency-Key: demo-click-0001
{
  "action": "click",
  "x": 320,
  "y": 240,
  "button": "left",
  "expected_frame_id": "frm_42_7",
  "expected_desktop_generation": 12
}
```

```json
// POST /v1/sandboxes/{sandbox_id}/tools:browser
// Headers: Authorization: Bearer <token>, Idempotency-Key: demo-nav-0001
{
  "action": "navigate",
  "url": "http://127.0.0.1:18080/counter",
  "expected_desktop_generation": 12
}
```

```json
// 回执丢失且无法确认结果时的响应（禁止客户端换新键补点）
{
  "call_id": "019b8240-d601-7000-8000-000000000001",
  "status": "OUTCOME_UNKNOWN",
  "retryable": false,
  "desktop_blocked": true
}
```

### 3.2 身份、幂等与派发围栏

| 标识 | 生成与作用域 | 不变量 |
| --- | --- | --- |
| `Idempotency-Key` 与请求指纹 | 调用方提供键，API 在 `(org_id, principal, sandbox_id)` 作用域下绑定 | 键限长，数据库仅存跨版本稳定的键摘要（避免密钥轮换产生双去重键）。请求指纹使用版本化规范编码 + 带密钥摘要（记录密钥版本），覆盖工具、动作、参数、`expected_frame_id`、`expected_desktop_generation` 与协议版本；排除 trace、重试时间与服务端当前路由。跨工具复用同键改参亦冲突 |
| `call_id` | API 生成的 UUIDv7（逻辑写调用） | 跨 API/Data Plane 副本、断线重试与挂起恢复保持稳定；重试优先命中既有 `call_id`，不分配新 ID |
| `action_id` | 提交 `begin_dispatch` 时生成的 UUIDv7 | 绑定唯一一次派发；进入 `PENDING` 或 `OUTCOME_UNKNOWN` 后严禁换 `action_id` 重发 |
| `execution_id`、`route_generation`、节点激活身份 | 来自当前受信路由 | `sbx-mgr` 核对当前执行实例；路由换代后旧工具许可与在途流立即失效 |
| `desktop_generation` 与 `boot_id` | 控制面持久单调代次 + `space-guest` 单进程启动 UUIDv7 | 快照恢复会回滚 Guest 内存中的 `boot_id` 与 `Actions` 缓存，故必须以控制面持久 `desktop_generation` 为主围栏；跨代或跨 `boot_id` 回执不能证明本次动作结果 |
| `frame_id` 与 `policy_version` | `space-guest` 出帧生成；出口策略由 API 读取沙箱有效 `NetworkPolicy` + `network_policy_generation` 下发确认 | 输入前在 `space-guest` 桌面锁内同时复核 `desktop_generation`、`boot_id`、`policy_version` 与当前画面 |

日志、指标和数据库均禁止记录凭据、完整 URL、剪贴板/输入文本、截图字节或窗口标题。

### 3.3 共享存储与写调用状态机

由 `pplx-space-agent-ui-store` 持有两张 PostgreSQL 表（首版不修改 `sandboxes` 既有表结构）：
- **`agent_tool_calls`**：主键 `call_id`；唯一约束 `(org_id, principal_id, sandbox_id, idempotency_key_hash)` 与 `action_id`；普通索引 `(status, updated_at)` 便于运维按年龄巡检未决调用。保存 `tool`（`computer | browser`）、请求指纹及密钥版本、`status`、`version`、`cancel_requested`、`desktop_generation`、`boot_id`、`execution_id`、`route_generation`、`deadline_at`、结果码与脱敏结果摘要 JSONB（遵循“文档列用单一类型化 Rust 结构体映射 `JSONB`”约定）。
- **`agent_ui_gates`**：以 `sandbox_id` 为主键（每个桌面仅一行），保存 `desktop_generation`、`active_call_id`、`fenced_reason`（`OUTCOME_UNKNOWN` 隔离原因）、`frozen_for_lifecycle`（挂起/快照冻结标记）与 `version`。合并为单流后，不再需要旧入口归属字段。

| 当前状态 | 允许事件 → 下一状态 | 事务与并发规则 |
| --- | --- | --- |
| 无记录 | `reserve_call` → `RESERVED` | 固定锁序：**先锁 `agent_ui_gates`，再操作 `agent_tool_calls`**。同键命中直接返回已有调用（优先于“桌面忙”）；同键异参返回冲突；桌面被其他调用占用或已隔离/冻结则拒绝 |
| `RESERVED` | `begin_dispatch` → `PENDING`；预检失败/超时/取消 → `NOT_DISPATCHED` | 按 `version` + `desktop_generation` + `active_call_id` 条件更新，仅事务提交成功的唯一竞争者拿到一次性派发许可 |
| `PENDING` | 可信终态回执 → `SUCCEEDED` / `FAILED` / `CANCELLED` | 终态落库与释放 `agent_ui_gates.active_call_id` 在同一事务中完成；若已产生部分副作用须保留效果说明 |
| `PENDING` | 断线、超时、回执缺失 → `OUTCOME_UNKNOWN` | 保留原 `action_id`/`boot_id`/`desktop_generation` 与桌面隔离状态；只允许核对原回执或发有确认的取消，禁止补发 |
| `OUTCOME_UNKNOWN` | 原服务可信回执 → 已知终态；或证实旧执行已退役/换代隔离 → 保持 `OUTCOME_UNKNOWN` 并解除桌面阻塞 | “调用结果状态”与“桌面是否允许新代次接单”分离；仅凭 TTL 过期、`NotFound`、进程重启、缓存驱逐或客户端断线**不得**解锁桌面 |
| 已知终态 | 重复完成、重试、取消 | 返回原脱敏结果；矛盾回执记录告警，不覆盖终态、不误释放其他调用的锁 |

**单次写入操作顺序（外部 RPC 与流传输一律在数据库事务外执行）**
1. Data Plane 调 `AuthorizeToolCall`（鉴权、组织与 `IncubatingHidden` 校验），拒绝则不读请求体。
2. Data Plane 有界读取并规范化请求，调 `PrepareToolCall`（重查权限、同键去重、预留调用与桌面、解析当前运行态路由、验证模板资格）。
3. 预检：`GetUiStatus` 获取当前 `space-guest` 的 `boot_id`、`desktop_generation` 与生效 `policy_version`；若策略版本落后，先调内部 `SyncBrowserPolicy` 并确认生效。
4. `BeginToolDispatch` 条件提交 `RESERVED → PENDING`，签发绑定全部派发身份与请求摘要的短期 Ed25519 工具许可。若预检失败且未发许可，条件落为 `NOT_DISPATCHED` 并释放桌面。
5. Data Plane 携工具许可调用 Worker → `sbx-mgr` → `spaced-host` → `spaced` → `space-guest` 执行 `ExecuteUiAction`。
6. `CompleteToolCall` 核对原身份后条件提交终态并释放桌面；断线或响应丢失则标记 `OUTCOME_UNKNOWN`，后续重试/查询/取消触发有界的 `GetUiReceipt` / `CancelUiAction` 核对。

**崩溃窗口规则**：若 PG 已提交 `PENDING` 但派发许可响应在返回 Data Plane 前丢失，接管副本无法证明首个副本未发出请求。此时必须宁可牺牲本次可用性，通过原 `space-guest` 的 `CancelUiAction` 登记“阻止迟到派发”的取消记录，或待原执行实例彻底隔离退役后才可解锁桌面。

### 3.4 端到端验收纵向用例

1. 在固定分辨率与字体的本地测试页中放置按钮与外部计数器（在页面外独立统计真实点击次数，不以返回值推断）。
2. 调用 `POST /tools:browser` `navigate` 打开测试页（另测未放行域名被 `127.0.0.1:893` 出口策略拦截）；随后调用 `screenshot` 验证 PNG 可解码、长度与 SHA-256 摘要正确。
3. 调用 `POST /tools:computer` `observe` 获取首帧 PNG、`Space-Frame-Id` 与 `Space-Desktop-Generation`。
4. 携稳定 `Idempotency-Key`、`expected_frame_id`、`expected_desktop_generation` 与按钮坐标调用 `tools:computer` `click`，在 `space-guest` 已执行点击、Data Plane 尚未落库回执处人为断连。
5. 向第二个 Data Plane 副本原样重送该请求，命中同一 `call_id` 后查询 `GET /tool-calls/{call_id}`：若原 `space-guest` 仍持有匹配回执，最终追认为 `SUCCEEDED` 且外部计数恰为 1；若同时丢失回执（缓存驱逐或换代），保持 `OUTCOME_UNKNOWN` 且计数仍为 1。
6. 复用原键改坐标返回冲突；已确认释放桌面的分支用新键配旧帧返回 `STALE_FRAME`；结果未知且未隔离的分支阻止新写；撤销主体授权后连历史 `GET /tool-calls/{call_id}` 也不可读取。

---

## 4. 分阶段实施计划

每个阶段均可拆分为独立可编译、可评审、带自动化证据的 PR。跨服务新增 RPC 时，proto 定义、生成代码、所有 trait 实现、测试替身与默认拒绝分支必须在同一 PR 内合齐。

| 阶段 | 核心交付 | 前置 | 退出条件 |
| --- | --- | --- | --- |
| **M1.0** | 核心引擎迁入 SPACE 分层 crate，彻底删除 `agent-execution/`，锁定纯 Rust 单测基线 | 无 | 单一 `Cargo.toml`/`Cargo.lock` 与 `cargo arch` 全绿；`Actions`、帧编码/围栏、CDP/出口代理单测通过 |
| **M1.1** | `agent_ui.proto`、全链路生成代码、Host/Guest 按连接能力协商 | M1.0 | 新协议在 Cargo 与 Bazel 下通过；普通 Linux 与旧 Guest 默认拒绝 UI |
| **M1.2** | `space-guest` 单进程私有 UDS、vsock 转发、流式 PNG、`agent-sandbox` 模板原地升级 | M1.1 | Host 在 Docker/Firecracker 中读取真实 PNG；`user` 无法访问 UDS 与旧端口 |
| **M1.3** | 节点转发、控制面授权服务、数据面只读路由（**首个可评审里程碑**） | M1.2 | 隐藏路由端到端返回可解码 PNG；未授权请求进入 Guest 次数为 0 |
| **M1.4** | PG 共享存储 `agent-ui-store`、写状态机、`tool-calls` 查询与取消接口 | M1.0（4A 可并行）/ M1.3（4B） | 双 PG 连接并发竞争测试通过，仅单一副本拿到派发许可 |
| **M1.5** | Computer 严格 `click` + Browser `navigate`/`screenshot`/`click`、出口策略同步、取消与崩溃追认 | M1.3、M1.4 | 双副本、跨工具串行、策略拦截、取消与断线追认测试通过，计数恒为 1 |
| **M1.6** | `pause/resume` 与 `suspend/restore` 生命周期屏障、Firecracker `space_smoke` 验收 | M1.5 | 挂起前冻结并排空，恢复后代次推进、旧帧与旧许可失效，3 个新 smoke 场景通过 |

---

### M1.0　单工作区合入与目录清理

**目标**：建立干净的 SPACE 单工作区起点，不再维护两份 `Cargo.lock` 或 HTTP/UDS 双适配器。

1. **新建领域层 crate `crates/l20_domain/agent/ui/model`（`pplx-space-agent-ui-model`）**：
   - 迁入 `FrameToken`、Computer/Browser 动作领域类型与输入校验限额（坐标、文本长度、selector 长度、帧大小 4 MiB 上限）。
   - 定义不可混用的 `CallId`、`ActionId`、`DesktopGeneration` 新类型。
   - 实现写调用状态机纯函数转换（覆盖第 3.3 节全部状态与事件）以及版本化规范请求指纹，并编写表驱动单测。
2. **新建 `space-guest` 服务库 `crates/l40_api/agent/ui/guest`（`pplx-space-agent-ui-guest`）与入口 `crates/l50_app/agent/ui/svc`（产物 `space-guest`）**：
   - 迁入 `guest-ctl/src/service/actions.rs`（含本地已写的 `lookup` 与 `ReceiptLookup`），将 `StoredReceipt` 改为保存强类型小型脱敏回执（不再缓存 Axum HTTP `Response` 字节）。补全取消先到、执行中取消、完成后取消、缓存驱逐与时间窗口的确定性屏障测试。
   - 迁入 `computerd` 的 `x11/`、`frame.rs`、`capture.rs`、`backend.rs`：删除 `server.rs` 中的 Axum HTTP :892 与 `guest.token` 代码；在 `RawFrame` 直接暴露 `encode_png(&self, limit: usize) -> Result<Vec<u8>, ...>`（不再强制 Base64 编码），保留全套 X11 动作与围栏实现供 M1/M2 使用。
   - 迁入 `browserd` 的 `cdp/`、`egress_proxy.rs`、`backend.rs`：删除 Axum HTTP :891 与 `guest.token`；将 `egress_proxy` 的策略模型直接替换为 `pplx_space_net_common::NetworkPolicy`，保留全套 CDP 动作与受控代理 `:893` 实现。
3. **迁移桌面模板资产、构建工具与本地 Docker 夹具**：
   - 将 `agent-execution/docker/agent-sandbox-dev/guest/*` 迁至 `templates/firecracker/recipes/agent-sandbox/`（并在 [templates/firecracker/recipes/BUILD.bazel](../templates/firecracker/recipes/BUILD.bazel) 暴露）。
   - 将 `publish_template.rs` 迁至 `crates/tools/agent/sandbox/template`，改为打包单个 `space-guest` 二进制与 `templates/firecracker/recipes/agent-sandbox/`。
   - 将开发用 Dockerfile 精简迁至 `crates/l40_api/agent/ui/guest/docker/`，用于本地无 KVM 的真实 Xvfb + Chromium + nftables 测试。
4. **移除 `agent-execution/` 目录**：
   - 删除 `agent-execution/`（含 `gateway`、`space-client`、`mock-space`、`guest-ctl` CLI 与 `schemas/`）。
   - 同步根 `Cargo.toml`、`Cargo.lock`、`ARCHITECTURE.toml` 与新增 crate 的 `BUILD.bazel`。

**退出检查**：`cargo arch` 通过；`cargo test --locked -p pplx-space-agent-ui-model -p pplx-space-agent-ui-guest` 全绿；仓库内不再存在第二份 `Cargo.toml` 或 `agent-execution/`。

---

### M1.1　增量协议、生成链与按连接能力协商

1. **定义 `proto/spaced/operations/v1/agent_ui.proto`**（包 `space.spaced.operations.v1`，与 `operations.proto` 同包）：
   - 仅暴露强类型操作，拒绝未识别枚举与空 `oneof`，禁止透传任意 CDP 方法、shell 命令或任意路径：
     | RPC | 类型与核心字段 | 约束 |
     | --- | --- | --- |
     | `GetUiStatus` | unary；返回 `boot_id`、`desktop_generation`、已生效 `policy_version`、X11/CDP/Proxy 就绪态 | 只读预检，不创建副作用 |
     | `ObserveUi` | server stream；请求含来源（`Computer` / `Browser`）、字节上限、期望 `desktop_generation`；响应 `oneof { UiFrameHeader header; UiFrameChunk chunk; }` | 先发帧头（`frame_id`、宽高、`total_bytes`、`sha256`、`desktop_generation`），再发连续 `offset + data` 块 |
     | `SyncBrowserPolicy` | unary；受信 `NetworkPolicy` 序列化载荷、`policy_version`、摘要 | 内部专用，调用方不能自填策略 |
     | `ExecuteUiAction` | unary；含 `call_id`、`action_id`、预期 `boot_id`/`desktop_generation`/`policy_version`、动作 `oneof`（M1：`ComputerClick`、`BrowserNavigate`、`BrowserClick`） | 返回小型脱敏回执 |
     | `GetUiReceipt` | unary；原 `boot_id`、`desktop_generation`、`action_id` | 区分 `Running` / `Finished` / `Evicted` / `Unknown`，严格只读无副作用 |
     | `CancelUiAction` | unary；原 `boot_id`、`desktop_generation`、`action_id`、取消期限 | 区分已阻止迟到派发、已停止、已完成、无法确认 |
2. **打通单工作区生成链**：
   - 核对 [platform.proto](../proto/spaced/platform/v1/platform.proto) 的 `GUEST_OPERATION_OBSERVE = 10` 与 `GUEST_OPERATION_ACTION = 11`。
   - 在 [guest.proto](../proto/spaced/bridge/guest/v1/guest.proto) 与 [host.proto](../proto/spaced/host/v1/host.proto) 引入 `agent_ui.proto` 并新增 `service AgentUi`（同时供 `spaced-host ↔ spaced` vsock 与 `spaced ↔ space-guest` 私有 UDS 直接复用，免除二次编解码）。
   - 在 [manager.proto](../proto/sandbox/manager/v1/manager.proto) 与 [worker.proto](../proto/node/api/v1/worker.proto) 沿用 `Spaced*`（`sandbox_id + operation`）包装 6 个 RPC；保持 `proto/spaced/worker/v1` 不变。
   - 更新 [spaced/guest/protocol/build.rs](../crates/l20_domain/spaced/guest/protocol/build.rs) 将 `operations.proto` 与 `agent_ui.proto` 放同一编译组，映射 `UiFrameChunk.data` 为 `Bytes`，对含像素与输入文本的请求/帧消息配置 `skip_debug`。同步更新 [spaced/protocol/build.rs](../crates/l20_domain/spaced/protocol/build.rs)、[sbx/mgr/protocol/build.rs](../crates/l20_domain/sbx/mgr/protocol/build.rs)、[node/api/client/build.rs](../crates/l40_api/node/api/client/build.rs) 及 [proto/BUILD.bazel](../proto/BUILD.bazel) 和各受影响 `BUILD.bazel`。
   - 在 `pplx-space-spaced-guest-protocol` 新增 `ui_frame.rs` 纯函数帧流校验器（校验宽高/像素乘积防溢出、总长 ≤ `min(req_limit, 4 MiB)`、`offset` 严格递增、单块 1..=64 KiB、PNG 魔数与最终 SHA-256 摘要）并写表驱动单测。
3. **按连接能力协商与模板资格**：
   - [GuestPlatform::linux](../crates/l20_domain/spaced/guest/protocol/src/platform.rs) 默认能力集与 [historical_linux_capabilities](../crates/l40_api/spaced/host/server/src/guest_connection.rs) 保持不变，不向普通 Linux 镜像授予 UI 权限。
   - 在 [allowed_guest_operations](../crates/l20_domain/spaced/protocol/src/lib.rs) 与 Host 侧引入默认关闭的桌面模板资格属性（不放宽通用 `QualifiedGuestAgent::LinuxV1`）。[OperationClient::authorize](../crates/l40_api/spaced/host/server/src/guest_connection.rs) 在实际派发连接上取“模板资格 ∩ 本机实现 ∩ 当前连接 Guest 声明”的交集；分别测试普通 Linux 自报能力、合格镜像未声明、旧 Guest、仅声明 `Observe` 拒绝 `Action`、重连后能力收缩等用例。

---

### M1.2　`space-guest` 私有 UDS、vsock 转发与模板原地升级

1. **`space-guest` 单进程 UDS 服务**：
   - 在 `crates/l40_api/agent/ui/guest/src/server.rs` 实现 `AgentUi` gRPC 服务端，监听 `/run/agentui/agent-ui.sock`；连接建立时校验 `SO_PEERCRED`（生产环境仅放行 `root`，单测通过注入预期 UID 测试）。
   - 启动时校验初始化标记 `/run/agent-init/ready`，绑定 `127.0.0.1:893` 出口代理（初始为 default-deny，等待控制面 `SyncBrowserPolicy` 下发有效策略前拒绝出网与输入），初始化单一 `boot_id`、单一 `Actions` 表与单一进程内 `tokio::sync::Mutex` 桌面锁。
   - 实现 `ObserveUi`（Computer 抓屏与 Browser 截图均直接输出原始 PNG 字节，按 64 KiB 分块流式发送，每流最多排队 2 块，拿到一致帧后立即释放桌面锁；客户端断连时生产任务立即退出）。
2. **`spaced`（Guest）与 `spaced-host` 转发**：
   - 在 [spaced/guest/server/src/platform/unix/](../crates/l40_api/spaced/guest/server/src/platform/unix/mod.rs) 新增 `agent_ui.rs`，仅负责字段与截止时间校验、通过私有 UDS（校验对端 UID 为 `agentui`）转发到 `space-guest`，保留 vsock Host CID 校验；非 Linux 平台保持可编译且能力关闭。
   - 在 [meta.rs](../crates/l40_api/spaced/guest/server/src/platform/unix/meta.rs) 的 `current_wait_ready_response` 中，仅当受信安装标记 `/run/agent-init/ready` 存在且 `space-guest` UDS 就绪检查通过时，才在 `WaitReady` 中声明 `Observe` 与 `Action`。
   - 在 `crates/l40_api/spaced/host/server/` 新增 `agent_ui.rs`（仿照 [filesystem.rs](../crates/l40_api/spaced/host/server/src/filesystem.rs)），转发前在同一连接执行 `authorize` 并保留 Host UDS 调用方鉴权。
3. **原地升级 `agent-sandbox` 模板与启动脚本**：
   - 更新 [templates/firecracker/recipes/agent-sandbox.toml](../templates/firecracker/recipes/agent-sandbox.toml)：移除 `agent-browserd`、`agent-computerd`、`agent-guest-ctl` 拷贝步骤与原 `browserd`/`computerd` 两个 app；改为拷贝单个 `bin/space-guest` 与 `templates/firecracker/recipes/agent-sandbox/`，在 `set-runtime` 中合并为一个 `space-guest` app（以 `agentui` 运行，就绪探针改为 `space-guest --healthcheck` 检测私有 UDS，替代原 `curl :891/:892`）。
   - 同步更新 `templates/firecracker/recipes/agent-sandbox/` 下的 `install.sh`（仅安装 `/usr/local/bin/space-guest` 并赋予 `cap_net_bind_service`）、`init.sh`（移除 `/run/agentui/req` 与 `/run/agentui/resp` spool 目录，保留 `/run/agentui`、`Xauthority`、`ip_unprivileged_port_start=1024` 与 nftables 加载）、`launch`（合并为 `space-guest` 分支）与 `agent-sandbox.nft`（删除 `:891`、`:892` 规则，保留 `:9222` 与 `:893` 约束）。

**验收**：在本地 Docker 桌面容器与真实 Firecracker VM 中，由 `spaced-host` 经 vsock → `spaced` → UDS → `space-guest` 读取可解码 PNG；普通 `user` 访问 UDS 或尝试直连 `:9222`/`:893` 均被拒绝；中途断开读流后资源与并发许可立即回收，下次观察成功。

---

### M1.3　节点转发、授权服务与只读观测链路（首个可评审里程碑）

1. **节点层转发（`sbx-mgr` + `node-api`）**：
   - 在 [sbx/mgr/server/src/service/](../crates/l40_api/sbx/mgr/server/src/service/) 新增 `grpc_spaced_agent_ui.rs`，参考 [grpc_spaced_files.rs](../crates/l40_api/sbx/mgr/server/src/service/grpc_spaced_files.rs) 实现路由授权、连接 Host、`route_stream_identity_token` / `fence_status_stream` 身份围栏与并发 guard 释放。
   - 更新 [adapter.rs](../crates/l40_api/sbx/mgr/server/src/service/adapter.rs)、[spaced_bridge_policy.rs](../crates/l40_api/sbx/mgr/server/src/service/spaced_bridge_policy.rs)（全部 6 个 UI RPC 均要求 `RouteTokenRequired` + 独立工具许可校验，禁止透传白名单外 metadata）、[worker.rs](../crates/l40_api/node/api/server/src/worker.rs) 及所有模拟实现。
   - 在 [restart_handoff.rs](../crates/l40_api/node/api/server/src/restart_handoff.rs) 单独分类：`ObserveUi` / `GetUiStatus` / `GetUiReceipt` 仅允许在首条消息发出前且目标执行身份不变时重建；`ExecuteUiAction` / `CancelUiAction` / `SyncBrowserPolicy` 禁止传输层自动重放。
2. **短期 Ed25519 工具许可与共享封装（`crates/l40_api/native/agent/tools`）**：
   - 沿用 [api/route 的 Ed25519 基础设施](../crates/l20_domain/api/route/src/ed25519.rs)，定义独立短期工具许可，绑定 `org_id`、`principal`、`sandbox_id`、`execution_id`、`route_generation`、精确 RPC 名、`desktop_generation`、`policy_version`、规范化请求摘要、截止时间（写入时另绑定 `call_id` 与 `action_id`）。
   - `sbx-mgr` 收到请求后重新计算规范摘要并核对全部字段；普通 bridge route token 不能单独调用 UI，观察许可不能用于写入。
3. **控制面授权服务与数据面只读路由**：
   - 参照 [native_file_access.proto](../proto/node/api/v1/native_file_access.proto) 新增 `proto/node/api/v1/native_agent_tool_access.proto`（M1.3 先接 `AuthorizeToolCall`、`PrepareToolCall`，M1.4 扩展 `BeginToolDispatch`、`CompleteToolCall`），在 [ingress_activation.rs](../crates/l40_api/control/plane/src/ingress_activation.rs) 注册并在 [rpc/auth/src/k8s.rs](../crates/l40_api/rpc/auth/src/k8s.rs) 登记调用者白名单。
   - 控制面新增 `crates/l40_api/control/plane/src/native_agent_tool_access.rs`（仿照 [native_file_access.rs](../crates/l40_api/control/plane/src/native_file_access.rs)），完成原生鉴权、`owner_scope`、组织检查与 `IncubatingHidden` 门禁，并适配 [hidden_operations.rs](../crates/l40_api/control/plane/src/routes/public/hidden_operations.rs) 对 Data Plane 隐藏路由的断言。
   - 数据面在 [crates/l40_api/data/plane/server/src/](../crates/l40_api/data/plane/server/src/) 新增 `native_agent_tools.rs`（仿照 [native_files.rs](../crates/l40_api/data/plane/server/src/native_files.rs)）：先预授权再有界消费请求体（用首次读取即报错的测试 body 证明拒权请求零读取正文）；调用 Worker 流式转发 PNG 并挂接 `ui_frame.rs` 逐块校验，禁止整帧缓存。本阶段所有写动作均返回拒绝。

**验收**：端到端通过隐藏路由完成 `tools:computer` `observe` 获取可解码 PNG；覆盖无凭据、撤权、错租户、未开隐藏门禁、篡改参数、过期许可、路由换代、慢客户端，未授权请求到达 Guest 次数恒为 0。

---

### M1.4　PostgreSQL 共享存储、写状态机与恢复查询

1. **存储层与迁移（可与 M1.1–M1.3 并行推进）**：
   - 新建 `crates/l30_storage/agent/ui/store`（`pplx-space-agent-ui-store`），在 `Cargo.toml` 声明 `agent_tool_calls` 与 `agent_ui_gates` 归属并在 `ARCHITECTURE.toml` 添加 `[rules.layers.store_users]`。
   - 按 [db/README.md](../db/README.md) 生成 `db/postgres/<UTC>_agent_tool_calls.{up,down}.sql`。
   - 实现具名结果返回的事务方法，严格固定锁序（先锁 `agent_ui_gates` 再操作 `agent_tool_calls`），所有状态推进带原状态、版本、`desktop_generation` 与当前占用者条件：
     - `reserve_call`、`begin_dispatch`、`request_cancel`、`complete_call`、`mark_unknown`、`resolve_receipt`、`fence_desktop`、`get_call`、`list_pending_calls`（运维按年龄排查）。
   - 去重键保留期与脱敏摘要清理分离，M1 期间不自动删除未决或 `OUTCOME_UNKNOWN` 记录，沙箱删除时按审计保留策略清理。
2. **控制面查询/取消接口与内部派发接口**：
   - 在 [routes.rs](../crates/l20_domain/public/api/src/routes.rs) 注册 `GET_TOOL_CALL`（`GET /v1/sandboxes/{sandbox_id}/tool-calls/{call_id}`）与 `CANCEL_TOOL_CALL`（`POST /v1/sandboxes/{sandbox_id}/tool-calls/{call_id}:cancel`），均标记 `IncubatingHidden`，在控制面挂载处理器并逐次复核主体与沙箱归属。
   - 在 `NativeAgentToolAccessApi` 补齐 `BeginToolDispatch` 与 `CompleteToolCall`：命中既有幂等键直接返回原调用并按需触发受限核对，不再分配新 `call_id`；结果未知时保持桌面隔离。

**验收**：使用真实 PostgreSQL 隔离夹具、两组独立数据库连接与同步屏障模拟双 API 副本，通过重复预留、同键异参、取消与派发竞争、完成与超时竞争、旧代回执迟到、组织隔离与权限撤销测试。

---

### M1.5　端到端写动作（Computer + Browser）、策略同步与崩溃追认

1. **接通全部控制与执行 RPC**：
   - 端到端接通 `GetUiStatus`、`SyncBrowserPolicy`、`ExecuteUiAction`、`GetUiReceipt`、`CancelUiAction`。
   - **出口策略同步**：控制面复用 [network_policy.rs](../crates/l40_api/control/plane/src/routes/public/network_policy.rs) 的逻辑读取沙箱有效 `NetworkPolicy` 与 `network_policy_generation`（若沙箱未配置策略则下发显式 default-deny 策略与基线版本），预检发现 `space-guest` 生效版本落后时先调 `SyncBrowserPolicy` 并在确认生效后再提交 `BeginToolDispatch`。策略未同步或代理异常时，**Computer 与 Browser 写动作一律拒绝**（因为 Computer 键鼠也能驱动浏览器访问网络）。
2. **`space-guest` 内单锁执行、围栏与取消**：
   - 统一执行路径：
     ```text
     校验工具许可、boot_id 与 desktop_generation
       → Actions::start 原子登记 action_id（重复或已取消直接返回已有状态）
       → 获取进程内共享桌面锁（带超时与取消感知）
       → 锁内复核取消标记、截止时间、生效 policy_version（Computer 另做严格帧围栏校验）
       → 最多进入一次 X11/CDP 后端并完成清理（如释放按键）
       → 写入小型脱敏 StoredReceipt → 释放桌面锁 → 返回回执
     ```
   - `GetUiReceipt` 仅拿轻量锁调用 `Actions::lookup`（绝不持锁 await，绝不产生取消或预留副作用）。
   - `CancelUiAction` 区分取消先到（登记拦截后续迟到派发）、执行中取消（触发取消令牌并等待后端清理后回传真实结果/部分效果）、已完成（返回原回执）及容量耗尽/超窗口（返回未确认）。
   - 执行任务由 `space-guest` `TaskTracker` 托管，客户端或上游流断开不得中断已登记动作的清理与回执落内存；后端 panic 显式记录为 `OutcomeUnknown`，严禁改写为成功或自动重试。
3. **Browser 默认隔离上下文**：
   - `space-guest` 为沙箱维护唯一的默认隔离 Chromium 上下文，按需延迟创建并在进程内存活；`navigate` 经 `:893` 强制执行出口策略与 Chromium 托管 `URLBlocklist`（拦截 `file://` 等本地协议）；`screenshot` 走 `ObserveUi` 流；`click` 校验 selector 长度后通过共享桌面锁串行执行。
   - Chromium 进程意外重启导致上下文失效时返回明确会话失效错误并推进状态，不静默回退到任意未知标签页。

**验收**：完整跑通第 3.4 节纵向用例及故障注入测试（F01–F10、F12），使用双副本与同步屏障验证：在预留后、提交派发后丢许可、点击后丢回执、存回执后断连、API 落库后丢响应 5 个崩溃窗口下，页面外部计数恒 ≤ 1，且 Computer 与 Browser 并发请求绝不交错输入。

---

### M1.6　生命周期屏障与 Firecracker Smoke 验收

1. **挂起与快照前的冻结排空**：
   - 排查控制面所有显式挂起、空闲自动挂起与快照入口（`suspend_sandbox`、`idle_suspend`、`create_snapshot`、`checkpoint`）及 Host [meta.rs](../crates/l40_api/spaced/host/server/src/meta.rs) 的 `prepare_suspend` / `notify_resume`。
   - 在 `agent_ui_gates` 同一行上，将生命周期冻结标记 `frozen_for_lifecycle` 与 `begin_dispatch` 互斥：冻结先赢则阻止新派发，派发先赢则等待在途调用进入明确终态或证实排空后再进入 Host `PrepareSuspend`。无法证明桌面静止时拒绝生成可复用快照并记录原因（禁止仅凭 gRPC 流关闭判定静止）。
2. **恢复后的代次推进与旧代围栏**：
   - `pause/resume`（内存驻留）：校验原执行与连接健康后恢复接单，保留已确认调用记录。
   - `suspend/restore`（持久快照恢复）按以下顺序执行：
     1. 控制面单调递增 `agent_ui_gates.desktop_generation`，绑定新执行与路由身份，保留所有历史 `agent_tool_calls` 记录（不依赖可能随快照回滚的 Guest 时钟或 `boot_id`）。
     2. 经 `NotifyResume` 重连 vsock 并重新协商能力，检查 `space-guest` 就绪并重新同步 `NetworkPolicy`，原 `frame_id` 与旧工具许可全部失效。
     3. 遗留的 `PENDING` / `OUTCOME_UNKNOWN` 调用只按原执行证据核对；快照恢复回来的旧内存缓存若不能证明结果则保持 `OUTCOME_UNKNOWN`。确认旧运行实例已退役、旧派发不可能再次到达后，解除 `frozen_for_lifecycle` 允许新代次接收新键。
   - 保持 ECW 的 `pause → suspend`、`resume → restore` 语义映射不变。M1 继续禁用桌面沙箱克隆或回退至历史快照。
3. **更新与新增 Firecracker `space_smoke` 场景**：
   - 原地更新 [native_agent_sandbox_desktop_restore.py](../space_smoke/scenarios/native_agent_sandbox_desktop_restore.py)：将 `APPS` 由 `("xvfb", "wm", "browser", "browserd", "computerd")` 更新为 `("xvfb", "wm", "browser", "space-guest")`，同步验证 `space-guest` 启动顺序、工作负载 cgroup 限额与挂起恢复。
   - 按 [space_smoke/AGENTS.md](../space_smoke/AGENTS.md) 扩展 Native 客户端夹具并新增以下 3 个类型化 Python 场景（使用独立测试沙箱与不可变模板摘要，结束核验清理）：
     | 拟增场景 | 核心断言 |
     | --- | --- |
     | `native.agent_ui_observe` | Computer `observe` 与 Browser `screenshot` PNG 可解码、尺寸与摘要正确，越权与未开隐藏门禁被拒，断流后再次观察正常 |
     | `native.agent_ui_call_recovery` | Browser 导航（含出口策略放行/拦截）与 Computer 单击计数页；同键重放命中原 `call_id`、异参冲突、取消状态可查、计数恒为 1 |
     | `native.agent_ui_restore_fence` | 持久 `suspend/restore` 后 `desktop_generation` 递增、旧帧返回 `STALE_FRAME`、重新观察获得新帧可点击、已完成键重试不增加计数 |

---

## 5. 验证矩阵与交付清单

### 5.1 必测故障矩阵

| 编号 | 注入场景 | 必过断言 | 最低证据层 |
| --- | --- | --- | --- |
| **F01** | 双副本同时提交相同键与参数 | 同一 `call_id`，仅 1 次派发，外部计数为 1 | PG 双连接集成 + 真实桌面 |
| **F02** | 同键修改坐标、按钮、URL、selector 或跨工具提交 | 返回冲突，原调用不变，新增输入为 0 | API 集成 |
| **F03** | `reserve_call` 成功后、`begin_dispatch` 提交前崩溃 | 条件终止为 `NOT_DISPATCHED`，迟到旧持有者拿不到许可 | PG 双连接集成 |
| **F04** | `begin_dispatch` 已提交但许可响应丢失 | 接管副本视为可能已发且绝不重发；仅在 `space-guest` 确认阻止迟到派发或旧执行隔离后解锁 | API + 模拟节点 |
| **F05** | `space-guest` 点击后回执响应丢失，换第二个 Data Plane 副本重试 | 经 `GetUiReceipt` 追认原回执成功，或保持 `OUTCOME_UNKNOWN`，计数恒为 1 | 双副本 + 真实桌面 |
| **F06** | 取消先到、执行中取消、完成后取消 | 分别验证阻止迟到执行（计数 0）、等待清理保留真实效果、不覆盖已知终态 | `space-guest` + PG |
| **F07** | `Actions` 缓存驱逐、UUIDv7 超窗口、`space-guest` 进程重启换 `boot_id` | 缺匹配回执不重发，旧动作不能解锁新调用 | 可控时钟 + PG |
| **F08** | PNG 流乱序、超 4 MiB、截断、摘要不符、慢客户端或中途断开 | 无损坏的 200 PNG 响应，内存有界，上游流与并发许可即时回收 | 流集成 + Docker/VM |
| **F09** | 画面像素/焦点变化、出口策略落后、代理不可用或路由换代 | 输入前拒绝，过时请求产生的新增输入为 0 | Xvfb / Chromium + VM |
| **F10** | 双客户端分别并发调用 Computer 与 Browser 写动作 | 进程内桌面锁保证严格串行，无交叉输入；并发查询/取消不被阻塞 | 真实 `space-guest` |
| **F11** | 动作进行中触发挂起/快照；恢复后重送旧键与旧帧 | 未静止时拒绝拍可复用快照；恢复后旧帧与旧许可失效，新帧可正常点击 | Firecracker |
| **F12** | 预授权后撤权、跨租户、未开隐藏门禁、篡改签名字段、向普通非桌面镜像发 UI 请求 | 拒绝读取与执行，不读取请求体，不泄漏历史调用，进入 Guest 次数为 0 | API + Data Plane + 节点 |

### 5.2 验证命令入口

所有命令均从仓库根目录运行，按 PR 范围执行；依赖 Docker、PostgreSQL、KVM 与授权 bench 的测试结果在 PR 中分别注明运行环境。

**架构约束与核心工作区测试（Cargo + Bazel）**

```sh
cargo arch
cargo test --locked -p pplx-space-agent-ui-model -p pplx-space-agent-ui-guest -p pplx-space-agent-ui-store
cargo test --locked -p pplx-space-native-agent-tools
cargo test --locked -p pplx-space-spaced-guest-protocol -p pplx-space-spaced-protocol
cargo test --locked -p pplx-space-spaced-guest-server -p pplx-space-spaced-host-server
cargo test --locked -p pplx-space-sbx-mgr -p pplx-space-node-api-server
cargo test --locked -p pplx-space-control-plane -p pplx-space-api -p pplx-space-data-plane-server
bazel test \
  //crates/l20_domain/agent/ui/model:unit_test \
  //crates/l20_domain/spaced/guest/protocol:unit_test \
  //crates/l20_domain/spaced/protocol:unit_test \
  //crates/l40_api/spaced/guest/server:unit_test \
  //crates/l40_api/spaced/host/server:unit_test
```

**无 KVM 的本地真实桌面 Docker 测试（`space-guest` 私有 UDS + Xvfb + Chromium + nftables）**

```sh
docker build -t space-agent-sandbox-dev \
  -f crates/l40_api/agent/ui/guest/docker/Dockerfile .
AGENT_UI_E2E_DOCKER=1 cargo test --locked -p pplx-space-agent-ui-guest \
  --test docker_uds_e2e -- --ignored --nocapture
```

**已发布 `agent-sandbox` 模板的 Firecracker `space_smoke` 验收**

```sh
SPACE_SMOKE_API_SURFACE=native E2B_TEMPLATE="agent-sandbox@${AGENT_SANDBOX_CONTENT_HASH}" \
  uv run --frozen -m space_smoke run \
  native.agent_sandbox_desktop_restore \
  native.agent_ui_observe \
  native.agent_ui_call_recovery \
  native.agent_ui_restore_fence
```

### 5.3 可观测性与性能验收

- **低基数指标**：按 `tool`（`computer | browser`）、`action`、`stage` 与有限结果码统计请求量、拒绝原因、`OUTCOME_UNKNOWN` 计数、恢复成功率、取消确认率、最老未决调用时长、活跃流数与传输字节。禁止将 `call_id`、`sandbox_id`、`url` 或主体 ID 写入指标标签。
- **性能记录**：在固定模板、VM 规格与静态测试页上，区分冷连接、热连接与恢复后首调用，记录首字节延迟、完整 PNG 延迟（p50/p95/p99）、单帧传输字节、`spaced`/`space-guest` 峰值内存以及单次写入的 PG 往返与锁等待时间，并区分工具执行耗时与传输耗时。

### 5.4 PR 评审检查单

- [ ] 明确所属阶段（M1.0–M1.6）、变更 crate、proto 与 Bazel 目标，确认 `cargo arch` 全绿且 `initial_openapi_baseline.json` 未被破坏。
- [ ] 列出本阶段执行的测试命令、环境（纯单测 / PG / Docker / Firecracker）、结果及对应的 F01–F12 编号；未运行的依赖环境测试显式说明原因。
- [ ] 说明新增表与协议在正常滚动部署中的前向兼容性（旧非桌面 Guest 明确拒绝 UI，新增表不破坏存量读写）。
- [ ] 确认脱敏、日志红线、合成测试夹具安全（遵守 `space-public-review`）以及测试资源清理。
- [ ] M1 结项前给出两条可复现端到端演示证据：(1) Browser 导航 + 出口策略校验 + Computer 观察与单击 + 断线后双副本追认；(2) 持久挂起恢复后旧代拒绝与新帧操作。
