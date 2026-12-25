# M1 实施路线｜复用 SPACE Session 实现 Computer 和 Browser

**决策**　采用方案 B。用一个 `AgentUi` 会话操作同一沙箱的 Computer 和 Browser。调用方创建一次会话，经现有 WebSocket Attach 多次发送动作、读取二进制截图和核对回执。普通命令仍用 `Process` 会话。桌面请求不启动 CLI，也不占用进程的 stdin、stdout 和重放游标。

**状态**　这是实现提案。基线为 `dev/agentic-tools` 的 `b8a02c8ea` 加本地修改。`AgentUi`、控制帧、数据库迁移及新服务尚未实现。下文使用拟定名称，已有代码以链接标出。保留单 Cargo/Bazel 工作区、单一非特权 `space-agent`、同一套模板和现有 Agent 动作范围。

## 先做哪一步

第一次打开 [01 的 0.1](m1/01-rust.md)，只跑已有的 Rust 回执测试。想先理解这次架构变化，可以直接做 [02 的 3.1](m1/02-session.md)，先在本地模拟会话，暂时不用虚拟机。

| 实施顺序 | 练习与交付点 |
| --- | --- |
| [01 · Rust 回执、PNG 与 Guest 服务](m1/01-rust.md) | M1.0–M1.2，迁移已有代码，Host 能从可信模板读取一帧 |
| [02 · 创建会话、Attach 和第一张图](m1/02-session.md) | M1.3，新增 Session 类型，扩展控制面和数据面，读通一张图 |
| [03 · 多副本去重与写动作](m1/03-api-store.md) | M1.4–M1.5，先做纯 Rust 状态机，再接 PG、点击、导航、查询和取消 |
| [04 · 断线、撤销、恢复与发布](m1/04-actions.md) | M1.6，跑跨连接故障矩阵和混合版本回滚演练 |

**当前工作区**　保留 [Observe 和 Action 枚举](../proto/spaced/platform/v1/platform.proto)、[Actions::lookup](../agent-execution/crates/guest-ctl/src/service/actions.rs) 与测试。修正 [PNG 测试草稿](../agent-execution/crates/computerd/src/frame/tests.rs) 后迁入新库。[路由清单](../crates/l20_domain/public/api/src/routes.rs) 里的 `TOOL_CALL_COMPUTER`、`TOOL_CALL_BROWSER` 是上一版的本地草稿，实施 M1.3 时用一个控制面创建路由替换。本文档调整不修改这些源码。

---

## 1. 代码收敛与目标架构

### 1.1 Guest 引擎迁移

将旧工作区中的引擎、测试和模板资产迁入 SPACE。新代码只提供 Session 入口。实际删除旧资产前先核对迁移验收、已部署依赖和回滚目标，见第 4 节。

| 原 `agent-execution/` 模块 | 处理方式 | 目标归属（SPACE 根工作区） |
| --- | --- | --- |
| `crates/computerd`（X11/XTest、剪贴板、帧围栏、PNG 编码） | 迁入并去除 HTTP :892 与 `guest.token`，保留完整后端实现 | `crates/l40_api/spaced/guest/agent`（`computer` 模块） |
| `crates/browserd`（Rust CDP 客户端、会话/下载/存储态、出口代理 :893） | 迁入并去除 HTTP :891 与 `guest.token`，改用 `pplx_space_net_common::NetworkPolicy` | `crates/l40_api/spaced/guest/agent`（`browser`、`egress_proxy` 模块） |
| `crates/guest-ctl/src/service/actions.rs`（`Actions`、`StoredReceipt`、`lookup`） | 迁入为进程内统一动作注册表（脱离 HTTP 响应体缓存） | `crates/l40_api/spaced/guest/agent`（`actions` 模块） |
| `crates/protocol`（`FrameToken`、动作类型、Guest 线协议限额校验） | 纯领域类型迁入 `agent/ui/model`；Guest 侧线协议限额与帧流校验归入 `spaced/guest/protocol`；旧 Gateway 信封与 `run_code`/`workspace` 类型废弃 | `crates/l20_domain/agent/ui/model` + [crates/l20_domain/spaced/guest/protocol](../crates/l20_domain/spaced/guest/protocol) |
| `docker/agent-sandbox-dev/guest/*`（三 UID 隔离、`init.sh`、`install.sh`、`launch`、`agent-sandbox.nft`、`chromium-policy.json`） | 迁入并原地适配 `space-agent`（移除 891/892 与 `agent-guest-ctl`） | `templates/firecracker/recipes/agent-sandbox/` |
| `docker/agent-sandbox-dev/Dockerfile` 与 `tests/docker_e2e` 桌面夹具 | 精简为无 KVM 环境的 `space-agent` 私有 UDS 桌面测试夹具 | `crates/l40_api/spaced/guest/agent/docker/` 与集成测试 |
| `crates/gateway/src/bin/publish_template.rs` | 改写为根工作区打包提交工具（打包 `space-agent` + `agent-sandbox/` 资产） | `crates/tools/agent/sandbox/template`（或后续合入 `space-admin-cli`） |
| `crates/gateway`（`run_code`、`workspaces`、本地 `artifacts`、SQLite、`MCP`、`export-schemas`） | 迁移验收及回滚确认后移除 | 无（命令与文件继续走 SPACE 原生 `commands` / `files:*`） |
| `crates/space-client`、`crates/mock-space`、`crates/guest-ctl`（CLI 命令桥与 spool）、`schemas/` | 迁移验收及回滚确认后移除 | 无（SPACE 内部直接 gRPC 调用，测试使用 SPACE 自身测试替身） |

### 1.2 从创建会话到一次输入

```text
客户端 ── POST /v1/sandboxes/{sandbox_id}/agent-ui-sessions ──► 控制面
       ◄── PublicSession { id, attach, scopes, expires_at } ──┘
                              │
客户端 ══ GET /v1/sessions/{session_id}/attach  升级 WebSocket ══ Data Plane
       ◄── attached、ui_ready、控制结果、PNG 二进制块 ────────────┤
       ── observe / screenshot / navigate / click / get_receipt / cancel ─►│
                                                               ├─ ClusterApi 解析 Session、路由及撤销状态
                                                               ├─ 控制面 AgentUiSessionControl → PG 调用与桌面占用
                                                               └─ WorkerApi → sbx-mgr → spaced-host
                                                                                 │ vsock
                                                                           spaced-guest (root)
                                                                                 │ 私有 UDS
                                                                           space-agent (agentui)
                                                                          ├─ X11 / XTest
                                                                          ├─ CDP → Chromium
                                                                          └─ EgressProxy :893
```

**连接的边界**　复用的是客户端到数据面的一条 WebSocket 和已有节点连接池。每个动作单独调用有时限的 Worker RPC，观察使用 server stream。无需让一条 gRPC 流跨越多次输入、重连或恢复。图像沿数据面原路返回，控制面只处理授权、状态和脱敏摘要。一个 Session 对应一个沙箱桌面的授权访问，断开不销毁该桌面。多个浏览器会话共享同一沙箱的默认上下文，需要独立桌面时分配不同沙箱。

| 现有能力 | 复用方式 | 新增工作 |
| --- | --- | --- |
| [创建会话](../crates/l40_api/control/plane/src/routes/public/sessions.rs) 与 [PublicSessionStore](../crates/l40_api/data/plane/sessions/src/lib.rs) | 所有权校验、创建幂等、attach token、列表和撤销 | 加 `SessionKind::AgentUi`、专属 ID、scope、类型化配置 |
| [WebSocket](../crates/l40_api/data/plane/server/src/native/websocket.rs) | 认证、通用 `attached`、流配额、排空 | 在 `bridge_attached_session` 单独分发 UI 帧，禁止走 process start |
| [会话解析](../crates/l40_api/internal/api/server/src/data_plane_sessions/session_route.rs) | 现有 Direct 节点传输与撤销机制 | UI 分支仅接受 running，禁止隐式唤醒，逐操作确认权限和执行身份 |
| [Guest 链路](../crates/l40_api/spaced/host/server/src/guest_connection.rs) | 连接校验、按连接协商 | 专用 AgentUi RPC 和动作许可，不通过命令、SSE 或端口代理 |

### 1.3 Guest 四层特权隔离与 `space-agent` 单进程优势

保留 Guest 内 `root`（`spaced`）、`agentui`（`space-agent`）、`agentbrowser`（Xvfb / openbox / Chromium）、`user`（普通命令沙箱用户）四层隔离。`space-agent` 归入 `spaced/guest` 模块家族但保持独立 crate 与二进制，确保 `spaced`（`spaced-svc`，root）不引入任何 X11、CDP 或 HTTP 代理依赖，普通非桌面镜像体积零增长。

将原 `browserd` 与 `computerd` 合并为单个非特权守护进程 **`space-agent`** 后，各组件按以下方式协作。

- **无 HTTP 891/892 与 `guest.token`**：`space-agent` 仅监听私有 UDS `/run/agentui/agent-ui.sock`（`/run/agentui` 目录由 `init.sh` 创建，两端强制校验 `SO_PEERCRED`：`spaced` 仅连 `agentui`，`space-agent` 仅接受 `root`）。`user` 与 `agentbrowser` 无法访问该 socket。
- **共享桌面锁和动作表**：Computer、Browser 与策略更新在 `space-agent` 进程内共享一把异步桌面互斥锁（`tokio::sync::Mutex`）、单一 `boot_id` 与单一 `Actions` 回执注册表。查询回执与取消操作走独立锁顺序，不被耗时动作阻塞。
- **出口策略确认**：Chromium 继续通过 `--proxy-server=http://127.0.0.1:893` 出网，并由 `agent-sandbox.nft` 强制阻止 `agentbrowser` 直连外部或非授权本地端口（`agent-sandbox.nft` 删除 891/892 规则，仅保留 `:9222` 与 `:893`；保留 `ip_unprivileged_port_start=1024` 与 `space-agent` 的 `cap_net_bind_service` 防止普通 `user` 抢占 `:893`）。Computer 与 Browser 执行输入前直接在进程内读取同一份 `EgressProxy` 已确认生效的 `policy_version`。

### 1.4 M1 范围边界与 M2 演进界限

- **M1 开放动作（外部协议与 API）**：
  - Computer：`observe`（只读单帧 PNG）、严格帧校验的 `click`（仅约定的按键与边界内坐标，强制 `expected_frame_id` 与 `expected_desktop_generation`）。
  - Browser：默认隔离上下文下的 `navigate`（经 `127.0.0.1:893` 出口策略校验）、`screenshot`（复用单帧 PNG 流）、`click`（限定长度的 selector 点击）。
  - 调用管理通过 WebSocket 的 `get_receipt` 与 `cancel` 发送。

- **M1 生命周期前置**：要求目标沙箱处于运行中（`running`）。沙箱暂停、停止或挂起时返回明确的可解释错误码，由调用方先通过现有生命周期接口恢复；恢复后控制面推进持久 `desktop_generation` 并失效旧帧与旧许可。
- **M2 延后项（同一单流上增量扩展）**：
  - 逐批为已迁入 `space-agent` 的其余 X11 动作（移动、双击、拖拽、键盘输入、剪贴板、smart/none 帧围栏、多帧捕获模式）与 CDP 动作（多上下文/多标签、`type`/`select`/`press`/`scroll`/`evaluate`/`snapshot`/下载/StorageState）补充强类型 proto `oneof` 与 WebSocket 控制帧类型。
  - 若需要无新请求时的后台自动收敛，在 [cluster-controller 协调器](../crates/l40_api/cluster/controller/server/src/reconcilers.rs) 新增限速巡检（复用同一组 store 条件更新，默认关闭）。
  - 若需支持自动唤醒（auto-wake），须在唤醒后重新鉴权、获取新路由并核查未决调用。

---

## 2. SPACE 分层 Crate 布局与 `archcheck` 约束

所有新增 crate 严格遵守 [crates/AGENTS.md](../crates/AGENTS.md)、[l20_domain/spaced/AGENTS.md](../crates/l20_domain/spaced/AGENTS.md)、[l40_api/spaced/AGENTS.md](../crates/l40_api/spaced/AGENTS.md) 与 [ARCHITECTURE.toml](../ARCHITECTURE.toml) 规则（`cargo arch` 必须全绿），同步维护根目录 `Cargo.toml`、`Cargo.lock` 与各目录 `BUILD.bazel`。

| 层级 | Crate 路径 | 包名 / 产物 | 职责与边界约束 |
| --- | --- | --- | --- |
| `l20_domain` | `crates/l20_domain/agent/ui/model` | `pplx-space-agent-ui-model` | 纯领域类型（不依赖 protocol crate，满足 `model_protocol` 约束）：不可混用的 `CallId`/`ActionId`/`DesktopGeneration`/`FrameToken`、写调用状态机与合法转换、请求规范化与带密钥版本指纹、输入限额常量。**零 I/O**（不依赖 `domain_fences`）；数据库编解码仅通过可选 `sqlx` feature 依赖 `pplx-space-sql-codec` |
| `l20_domain` | [crates/l20_domain/spaced/guest/protocol](../crates/l20_domain/spaced/guest/protocol)（既有，**归口全部 `space-agent` 协议变更**） | `pplx-space-spaced-guest-protocol` | 统一承载 `space-agent` 线协议与校验：编译 [platform.proto](../proto/spaced/platform/v1/platform.proto)（`Observe`/`Action`）、`proto/spaced/operations/v1/agent_ui.proto` 与 [bridge/guest/v1/guest.proto](../proto/spaced/bridge/guest/v1/guest.proto)（`service AgentUi`）；新增 `agent_ui_limits.rs` 与纯函数帧流校验器 `ui_frame.rs`（与 `filesystem_limits.rs`/`process_limits.rs` 并列），由 `spaced`、`space-agent`、`spaced-host` 直接共享 |
| `l30_storage` | `crates/l30_storage/agent/ui/store` | `pplx-space-agent-ui-store` | 持有 PostgreSQL `agent_tool_calls` 与 `agent_ui_gates` 两张表；在 `Cargo.toml` 声明 `[package.metadata.space.state]`，在 `ARCHITECTURE.toml` `[rules.layers.store_users]` 限定仅授权 `pplx-space-control-plane` 使用；按 [db/README.md](../db/README.md) 新增 UTC 时间戳迁移文件 |
| `l40_api` | `crates/l40_api/spaced/guest/agent`（**归入 `spaced/guest` 模块**） | `pplx-space-spaced-guest-agent` | `space-agent` 服务库（与 `spaced/guest/execution`、`spaced/guest/server` 同属 `spaced/guest`）：包含 `actions` 注册表、`computer`（X11/XTest/帧围栏/原始 PNG 编码）、`browser`（CDP 引擎/默认隔离上下文）、`egress_proxy`（直接消费 `pplx_space_net_common::NetworkPolicy`）及私有 UDS `AgentUi` gRPC 服务端（`SO_PEERCRED`、进程内共享桌面锁）。遵守 `l40_api/spaced/AGENTS.md`：遥测依赖置入可选 feature，不污染无 feature 默认构建 |
| `l20_domain` | [公共会话模型](../crates/l20_domain/public/api/src/lib.rs) | `pplx-space-public-api` | SessionKind、ID、scope、创建请求和 UI 帧 DTO |
| `l40_api` | [Session 服务](../crates/l40_api/data/plane/sessions/src/lib.rs)、[数据面](../crates/l40_api/data/plane/server/src/native/websocket.rs) | 现有 crate | 复用会话持久化与 Attach，UI 专用流适配器 |
| `l20_domain` | [路由凭据](../crates/l20_domain/api/route/src/capability.rs) | 现有 crate | 新增受限操作许可与校验，控制面持有签发权，节点负责核验 |
| `l40_api` | 既有服务 crate 原地扩展 | `spaced-guest-server`、`spaced-host-server`、`sbx-mgr`、`node-api-server`、`control-plane`、`data-plane-server` | 补齐 vsock/UDS 转发（`spaced/guest/server` 仅做轻量转发，不引入 X11/CDP）、连接能力协商、路由围栏、隐藏路由鉴权、状态机驱动与挂起/恢复屏障 |
| `l50_app` | `crates/l50_app/spaced/guest/agent/svc`（**归入 `spaced/guest` 应用层**） | `pplx-space-spaced-guest-agent-svc`（二进制名 **`space-agent`**） | 与 `spaced/guest/svc`（`spaced-svc`）、`spaced/guest/worker`（`spaced-filesystem-worker`）并列的极薄 `main`：解析运行参数、校验初始化标记、初始化日志并调用 `pplx_space_spaced_guest_agent::run` |
| `tools` | `crates/tools/agent/sandbox/template` | `pplx-space-agent-sandbox-template` | 仅用于模板构建与发布：确定性打包 `space-agent` 二进制与 `templates/firecracker/recipes/agent-sandbox/` 资产并提交 Admin API 构建任务（不进入任何生产服务依赖图） |

---

## 3. 公开协议、写入与恢复

### 3.1 会话生命周期

| 操作 | 协议 | 约束 |
| --- | --- | --- |
| 新建 | `POST /v1/sandboxes/{sandbox_id}/agent-ui-sessions` | 控制面 `NativeOperation::new`，`IncubatingHidden`，现有管理凭据、创建幂等键、组织和沙箱归属校验 |
| 连接 | `GET /v1/sessions/{session_id}/attach` | 现有 WebSocket 升级和 attach token。通用路由保持原有状态，只有新 kind 受 UI 门禁约束 |
| 会话管理 | `GET /v1/sandboxes/{sandbox_id}/sessions`、`GET /v1/sessions/{session_id}`、`DELETE /v1/sessions/{session_id}` | 复用公共查询、列表与撤销。会话撤销不删除动作回执 |
| 调用管理 | 同一连接上的 `get_receipt` 和 `cancel` | 已授权的后续会话也可以按原调用身份核对。M1 不额外发布工具 HTTP 路由 |

创建请求建议使用以下 body。首版只接受版本 1。`mode` 是权限上限，默认 `observe`，写权限须显式请求 `interact` 且服务端授权，否则拒绝。HTTP 的 `Idempotency-Key` 用于重放同一会话的创建，不能拿来代替每次动作的幂等键。

```json
{"version":1,"mode":"interact"}
```

创建成功返回 HTTP 201 和现有 [PublicSession](../crates/l20_domain/public/api/src/lib.rs)，`kind="agent_ui"`，ID 前缀拟用 `ui_`，`scopes` 含 `agent_ui:connect`。取响应的 `attach.url` 与 `attach.token`，`events_url` 为空。先校验地址属于配置的数据面来源。沿用已有首帧、Authorization header 或 WebSocket 子协议传递方式，任选一种。禁用 query token。管理凭据仅用于控制面。

**连接时序**　升级后完成认证，复用原有 `attached`。数据面核对 UI 权限、当前路由与服务就绪，再发 `ui_ready`。只有收到 ready 后才允许发送操作。Attach 本身不能启动进程、创建浏览器标签页、点击或隐式 wake。暂停、停止、挂起或代次过期时返回明确状态，由调用方完成生命周期操作后重新连接。

### 3.2 帧格式与完整示例

下面是首帧认证模式的示意记录。每行是独立的 WebSocket 文本消息。以 `type` 区分方向和操作，示例中令牌、ID、摘要等为占位值。`request_id` 仅在当前连接内匹配响应，`idempotency_key` 由调用方在写动作首次发送前生成并保留到结果确认。

```jsonl
{"type":"attach","token":"<attach-token>"}
{"type":"attached","session_id":"<session-id>","route_generation":8,"current_node_id":"<node>"}
{"type":"ui_ready","version":1,"desktop_generation":12,"mode":"interact"}
{"type":"ui_call","request_id":"r1","tool":"browser","action":"navigate","url":"https://example.test/","idempotency_key":"nav-1","expected_desktop_generation":12}
{"type":"ui_accepted","request_id":"r1","call_id":"<call-1>"}
{"type":"ui_receipt","request_id":"r1","call_id":"<call-1>","status":"SUCCEEDED"}
{"type":"ui_call","request_id":"r2","tool":"computer","action":"observe"}
{"type":"ui_frame","request_id":"r2","frame_id":"frm_42_7","desktop_generation":12,"width":800,"height":600,"total_bytes":1024,"sha256":"<64-hex>"}
```

此处服务端发送若干条二进制消息，按顺序拼接为一张 PNG。随后继续收发文本消息。

```jsonl
{"type":"ui_frame_end","request_id":"r2"}
{"type":"ui_call","request_id":"r3","tool":"computer","action":"click","x":320,"y":240,"button":"left","expected_frame_id":"frm_42_7","expected_desktop_generation":12,"idempotency_key":"click-1"}
{"type":"ui_accepted","request_id":"r3","call_id":"<call-2>"}
{"type":"get_receipt","request_id":"r4","call_id":"<call-2>"}
{"type":"ui_receipt","request_id":"r4","call_id":"<call-2>","status":"PENDING"}
{"type":"cancel","request_id":"r5","call_id":"<call-2>"}
{"type":"ui_receipt","request_id":"r5","call_id":"<call-2>","status":"OUTCOME_UNKNOWN","retryable":false,"desktop_blocked":true}
```

其他两个动作的独立请求示例，假设上一操作已结束、桌面可接单。

```jsonl
{"type":"ui_call","request_id":"r6","tool":"browser","action":"screenshot"}
{"type":"ui_call","request_id":"r7","tool":"browser","action":"click","selector":"#submit","expected_desktop_generation":12,"idempotency_key":"browser-click-1"}
```

- **文本控制**　沿用现有 Attach、心跳、关闭处理。在 UI 分支内使用独立的 serde 枚举与限制。拒绝客户端二进制、进程输入、未支持动作、重复在途 ID、超长字段及未知版本。连接级错误沿用既有错误与关闭语义。请求级 `ui_error` 必带 `request_id`、机器码与 `retryable`。已知调用带 `call_id`。
- **截图**　一个连接同时最多一个普通操作，忙时返回 `UI_BUSY`。只有一个二进制流，二进制消息无需额外 ID。帧头与结束消息必须匹配，按序检查长度与 SHA-256，限制每块 64 KiB、每图 4 MiB 及更低的请求配额。丢块、摘要错、过早关闭或缺少结束消息一律舍弃，重新 observe。浏览器截图不能替代 Computer 帧基线。
- **背压与取消**　一个读循环、一个有界写队列、一个普通操作任务。控制请求可独立执行，限制频率和并发，写入端独占 WebSocket sink。控制文本可穿插，二进制只属于当前图。写超时或队列持续饱和就关闭连接并释放读流。关闭连接不等同于取消动作。`ui_accepted` 只表示已持久化预留，绝不代表成功。
- **重连**　重新认证，获取新的 `ui_ready`。已知 `call_id` 先查回执。未收到 accepted 时用原键、原参数和新 `request_id` 找回调用。若凭据失效，通过控制面重新授权创建新会话。若令牌仍有效且会话仍绑定同一代次，可直接重新 Attach。新会话仍受相同主体、沙箱及恢复权限约束。禁止把断线前的发送队列整体重放。`after_seq`、`Last-Event-ID` 和 `events` 不适用于 UI。

### 3.3 身份、幂等与派发

创建、首次 Attach 和重连时都要核对当前授权。连接建立后，为会话过期、撤销、组织收权、路由失效和服务排空设置独立监听。空闲连接也要执行这些检查。确认失效后停止接受操作、丢弃未投递图片、关闭旧连接。已发动作继续由受信服务收尾。沿用现有 [数据面排空流程](../docs/architecture.md)，排空到期使用 1012 提示重连。普通会话的连接令牌期限和已连接会话的有效期分别处理。

恢复查询可以通过同一主体的新授权 Session 查询旧调用，不能用旧权限授权新输入。若写入开关已关，保留只查询和确认取消的受控恢复路径。读权限本身不赋予取消其他主体动作的权限。

| 身份 | 谁负责 | 规则 |
| --- | --- | --- |
| `session_id`、连接权限和撤销代次 | Session 服务 | 限定组织、有效主体、沙箱、授权模式和会话有效期。撤销时停止新派发 |
| `request_id` | 调用方 | 只关联该连接上的文本响应，不参与幂等或跨连接恢复 |
| `idempotency_key` 与请求指纹 | 调用方提供键，API 在 `(org_id, principal, sandbox_id)` 作用域下绑定 | 键限长，数据库仅存跨版本稳定的键摘要（避免密钥轮换产生双去重键）。请求指纹使用版本化规范编码 + 带密钥摘要（记录密钥版本），覆盖工具、动作、参数、`expected_frame_id`、`expected_desktop_generation` 与协议版本；排除 session_id、request_id、trace、重试时间与服务端当前路由。跨工具复用同键改参亦冲突 |
| `call_id` | API 生成的 UUIDv7（逻辑写调用） | 跨 API/Data Plane 副本、断线重试与挂起恢复保持稳定；重试优先命中既有 `call_id`，不分配新 ID |
| `action_id` | 提交 `begin_dispatch` 时生成的 UUIDv7 | 绑定唯一一次派发；进入 `PENDING` 或 `OUTCOME_UNKNOWN` 后严禁换 `action_id` 重发 |
| `execution_id`、`route_generation`、节点激活身份 | 来自当前受信路由 | `sbx-mgr` 核对当前执行实例；路由换代后旧工具许可与在途流立即失效 |
| `desktop_generation` 与 `boot_id` | 控制面持久单调代次 + `space-agent` 单进程启动 UUIDv7 | 快照恢复会回滚 Guest 内存中的 `boot_id` 与 `Actions` 缓存，故必须以控制面持久 `desktop_generation` 为主围栏；跨代或跨 `boot_id` 回执不能证明本次动作结果 |
| `frame_id` 与 `policy_version` | `space-agent` 出帧生成；出口策略由 API 读取沙箱有效 `NetworkPolicy` + `network_policy_generation` 下发确认 | 输入前在 `space-agent` 桌面锁内同时复核 `desktop_generation`、`boot_id`、`policy_version` 与当前画面 |

日志、指标和数据库均禁止记录凭据、完整 URL、剪贴板/输入文本、截图字节或窗口标题。

### 3.4 共享存储与写调用状态机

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

### 3.5 每个写操作如何执行

1. 数据面解析已认证的 UI 帧，用内部 `AgentUiSessionControl.PrepareUiCall` 绑定会话、执行和操作。控制面从受信会话数据恢复实际主体，复核权限、到期、撤销、组织门禁及模板资格。不能把客户端提交的 actor 或缓存的路由当作授权。
2. 在同一主体和沙箱范围先查询原键。命中就返回原调用或冲突。未命中才检查当前代次及占用、预留调用。提交成功后可发 `ui_accepted`。同一连接繁忙时仍允许按原键查询，客户端也可在新连接找回调用。
3. 受限预检查 `GetUiStatus` 并确认策略。`BeginUiDispatch` 再核对会话与撤销代次，按第 3.4 节条件提交。仅成功者拿到绑定原会话、调用、动作、路由和截止时间的短期许可。撤销先提交则禁止新派发，许可先提交则按可能已执行核对。
4. 数据面用路由凭据和动作许可调 Worker。`CompleteUiCall` 只允许受信服务回填原派发的结果，即使客户端已离线或权限已撤销也要完成内部收尾。客户端再次查询仍需授权。任何网络等待都在事务之外。
5. `GetUiCall` 支持按 `call_id` 或原 `idempotency_key` 二选一查询。`CancelUiCall` 只针对已有调用，先登记再向原服务发确认请求。取消请求已接收不代表点击已撤销。恢复时允许用新 Session 验权，但必须核对原派发身份。

**会话与桌面**　同一桌面的互斥键始终是 `sandbox_id`。每个连接的普通操作槽仅负责背压。不同连接、不同数据面副本或多个 Session 都不能绕过桌面占用。M1 允许同一有效会话重连，不承诺跨副本只有一个活跃 socket。若会话被撤销，所有连接都停止接单。已绑定的动作由服务继续核对。

**派发结果不明时的处理**　若 PG 已提交 `PENDING` 但派发许可响应在返回 Data Plane 前丢失，接管副本无法证明首个副本未发出请求。此时禁止重新派发。通过原 `space-agent` 的 `CancelUiAction` 登记“阻止迟到派发”的取消记录，或待原执行实例彻底隔离退役后才可解锁桌面。

**丢失 accepted 的恢复示例**　连接 B 可用以下单独的查询帧定位旧调用。若返回未找到，不能推断旧动作一定没有发生。只允许以原键和原参数让控制面原子查重，不能自动创建新键。

```json
{"type":"get_receipt","request_id":"r9","idempotency_key":"click-1"}
```

**重连示例**　在连接 A 导航到合成计数页，观察得到帧，再发送单击。点击发生后切断响应。连接 B 收到 ready 后先按原调用或原键查询。已获原回执时返回原结果。证据不足保持未知与隔离。两个分支的外部计数都应为 1。断流只丢弃半张图，不能重复执行导航或点击。

## 4. 分阶段实施计划

首个纵向交付点为 M1.3。M1.0 的纯 Rust 迁移和 M1.3 的 Session 骨架可独立进行。M1.4 可先开发存储测试。M1.5 需要已授权的读链路和可持久恢复的调用记录。M1.6 验证通过后再考虑试点。保持 [初始 OpenAPI 基线](../crates/l40_api/control/plane/src/routes/public_docs/compatibility/initial_openapi_baseline.json) 冻结。

### M1.0　单工作区合入与目录清理

**目标**：建立干净的 SPACE 单工作区起点，将 Guest 侧实现归入 `spaced/guest` 目录体系，不再维护两份 `Cargo.lock` 或 HTTP/UDS 双适配器。

1. **新建领域层 crate `crates/l20_domain/agent/ui/model`（`pplx-space-agent-ui-model`）**：
   - 迁入 `FrameToken`、Computer/Browser 动作领域类型与输入限额常量（坐标、文本长度、selector 长度、帧大小 4 MiB 上限）。
   - 定义不可混用的 `CallId`、`ActionId`、`DesktopGeneration` 新类型。
   - 实现写调用状态机纯函数转换（覆盖第 3.4 节全部状态与事件）以及版本化规范请求指纹，并编写表驱动单测。
2. **新建 `spaced/guest` 下的 `space-agent` 服务库与二进制入口**：
   - 服务库：`crates/l40_api/spaced/guest/agent`（`pplx-space-spaced-guest-agent`）；二进制入口：`crates/l50_app/spaced/guest/agent/svc`（`pplx-space-spaced-guest-agent-svc`，`[[bin]] name = "space-agent"`）。
   - 迁入 `guest-ctl/src/service/actions.rs`（含本地已写的 `lookup` 与 `ReceiptLookup`），将 `StoredReceipt` 改为保存强类型小型脱敏回执（不再缓存 Axum HTTP `Response` 字节）。补全取消先到、执行中取消、完成后取消、缓存驱逐与时间窗口的确定性屏障测试。
   - 迁入 `computerd` 的 `x11/`、`frame.rs`、`capture.rs`、`backend.rs`：删除 `server.rs` 中的 Axum HTTP :892 与 `guest.token` 代码；在 `RawFrame` 直接暴露 `encode_png(&self, limit: usize) -> Result<Vec<u8>, ...>`（不再强制 Base64 编码），保留全套 X11 动作与围栏实现供 M1/M2 使用。
   - 迁入 `browserd` 的 `cdp/`、`egress_proxy.rs`、`backend.rs`：删除 Axum HTTP :891 与 `guest.token`；将 `egress_proxy` 的策略模型直接替换为 `pplx_space_net_common::NetworkPolicy`，保留全套 CDP 动作与受控代理 `:893` 实现。
3. **迁移桌面模板资产、构建工具与本地 Docker 夹具**：
   - 将 `agent-execution/docker/agent-sandbox-dev/guest/*` 迁至 `templates/firecracker/recipes/agent-sandbox/`（并在 [templates/firecracker/recipes/BUILD.bazel](../templates/firecracker/recipes/BUILD.bazel) 暴露）。
   - 将 `publish_template.rs` 迁至 `crates/tools/agent/sandbox/template`，改为打包单个 `space-agent` 二进制与 `templates/firecracker/recipes/agent-sandbox/`。
   - 将开发用 Dockerfile 精简迁至 `crates/l40_api/spaced/guest/agent/docker/`，用于本地无 KVM 的真实 Xvfb + Chromium + nftables 测试。

4. **完成迁移再清理旧目录**。先运行已迁移的回执、帧和浏览器测试，核对构建、发布及模板引用。新发布物只走 `space-agent`，不维护第二条 UI 协议。确认无在途依赖且回滚镜像独立可用后，再移除旧工作区源码。

   - 同步根 `Cargo.toml`、`Cargo.lock`、`ARCHITECTURE.toml` 与新增 crate 的 `BUILD.bazel`。

**退出检查**　`cargo arch` 通过，`cargo test --locked -p pplx-space-agent-ui-model -p pplx-space-spaced-guest-agent` 通过，新构建不依赖 `agent-execution/`。

---

### M1.1　`spaced/guest` 协议扩展、生成链与按连接能力协商

本阶段全部 proto 与 Guest 线协议校验归口至 [crates/l20_domain/spaced/guest/protocol](../crates/l20_domain/spaced/guest/protocol)，严格遵循 [l20_domain/spaced/AGENTS.md](../crates/l20_domain/spaced/AGENTS.md) 的增量兼容契约。

1. **定义 `proto/spaced/operations/v1/agent_ui.proto`**（包 `space.spaced.operations.v1`，与 [operations.proto](../proto/spaced/operations/v1/operations.proto) 同包）：
   - 仅暴露强类型操作，拒绝未识别枚举与空 `oneof`，禁止透传任意 CDP 方法、shell 命令或任意路径：
     | RPC | 类型与核心字段 | 约束 |
     | --- | --- | --- |
     | `GetUiStatus` | unary；返回 `boot_id`、`desktop_generation`、已生效 `policy_version`、X11/CDP/Proxy 就绪态 | 只读预检，不创建副作用 |
     | `ObserveUi` | server stream；请求含来源（`Computer` / `Browser`）、字节上限、期望 `desktop_generation`；响应 `oneof { UiFrameHeader header; UiFrameChunk chunk; }` | 先发帧头（`frame_id`、宽高、`total_bytes`、`sha256`、`desktop_generation`），再发连续 `offset + data` 块 |
     | `SyncBrowserPolicy` | unary；受信 `NetworkPolicy` 序列化载荷、`policy_version`、摘要 | 内部专用，调用方不能自填策略 |
     | `ExecuteUiAction` | unary；含 `call_id`、`action_id`、预期 `boot_id`/`desktop_generation`/`policy_version`、动作 `oneof`（M1：`ComputerClick`、`BrowserNavigate`、`BrowserClick`） | 返回小型脱敏回执 |
     | `GetUiReceipt` | unary；原 `boot_id`、`desktop_generation`、`action_id` | 区分 `Running` / `Finished` / `Evicted` / `Unknown`，严格只读无副作用 |
     | `CancelUiAction` | unary；原 `boot_id`、`desktop_generation`、`action_id`、取消期限 | 区分已阻止迟到派发、已停止、已完成、无法确认 |
2. **归入 `spaced/guest` 协议生成与校验链**：
   - 核对 [platform.proto](../proto/spaced/platform/v1/platform.proto) 的 `GUEST_OPERATION_OBSERVE = 10` 与 `GUEST_OPERATION_ACTION = 11`。
   - 在 [proto/spaced/bridge/guest/v1/guest.proto](../proto/spaced/bridge/guest/v1/guest.proto) 与 [proto/spaced/host/v1/host.proto](../proto/spaced/host/v1/host.proto) 引入 `agent_ui.proto` 并新增 `service AgentUi`（`spaced-host ↔ spaced` vsock 与 `spaced ↔ space-agent` 私有 UDS 直接复用同一套 `spaced/guest/protocol` 生成的 `AgentUi` 服务，免除二次编解码）。
   - 在 [manager.proto](../proto/sandbox/manager/v1/manager.proto) 与 [worker.proto](../proto/node/api/v1/worker.proto) 沿用 `Spaced*`（`sandbox_id + operation`）包装 6 个 RPC；保持 [proto/spaced/worker/v1/worker.proto](../proto/spaced/worker/v1/worker.proto) 与 [proto/spaced/guest/v1/guest.proto](../proto/spaced/guest/v1/guest.proto) 的既有接口不变。
   - 更新 [spaced/guest/protocol/build.rs](../crates/l20_domain/spaced/guest/protocol/build.rs) 将 `operations.proto` 与 `agent_ui.proto` 放同一编译组，映射 `UiFrameChunk.data` 为 `Bytes`，对含像素与输入文本的请求/帧消息配置 `skip_debug`（并在 `lib.rs` 提供脱敏 `Debug` 实现，参照 `SendInputRequest`）。同步更新 [spaced/protocol/build.rs](../crates/l20_domain/spaced/protocol/build.rs)、[sbx/mgr/protocol/build.rs](../crates/l20_domain/sbx/mgr/protocol/build.rs)、[node/api/client/build.rs](../crates/l40_api/node/api/client/build.rs) 及 [proto/BUILD.bazel](../proto/BUILD.bazel) 和各受影响 `BUILD.bazel`。
   - 在 `crates/l20_domain/spaced/guest/protocol/src/` 新增 `ui_frame.rs`（纯函数帧流校验：宽高/像素乘积防溢出、总长 ≤ `min(req_limit, 4 MiB)`、`offset` 严格递增、单块 1..=64 KiB、PNG 魔数与最终 SHA-256 摘要）与 `agent_ui_limits.rs`（输入长度与消息大小校验），与 `filesystem_limits.rs` / `process_limits.rs` 对齐并补表驱动单测。
3. **按连接能力协商与模板资格**：
   - [GuestPlatform::linux](../crates/l20_domain/spaced/guest/protocol/src/platform.rs) 默认能力集与 [historical_linux_capabilities](../crates/l40_api/spaced/host/server/src/guest_connection.rs) 保持不变，不向普通 Linux 镜像授予 UI 权限。
   - 在 [allowed_guest_operations](../crates/l20_domain/spaced/protocol/src/lib.rs) 与 Host 侧引入默认关闭的桌面模板资格属性（不放宽通用 `QualifiedGuestAgent::LinuxV1`）。[OperationClient::authorize](../crates/l40_api/spaced/host/server/src/guest_connection.rs) 在实际派发连接上取“模板资格 ∩ 本机实现 ∩ 当前连接 Guest 声明”的交集；分别测试普通 Linux 自报能力、合格镜像未声明、旧 Guest、仅声明 `Observe` 拒绝 `Action`、重连后能力收缩等用例。

---

### M1.2　`space-agent` 私有 UDS、vsock 转发与模板原地升级

1. **`space-agent` 单进程 UDS 服务（`crates/l40_api/spaced/guest/agent`）**：
   - 在 `crates/l40_api/spaced/guest/agent/src/server.rs` 实现 `pplx_space_spaced_guest_protocol::proto::bridge_guest::agent_ui_server::AgentUi` 服务端，监听 `/run/agentui/agent-ui.sock`；连接建立时校验 `SO_PEERCRED`（生产环境仅放行 `root`，单测通过注入预期 UID 测试）。
   - 启动时校验初始化标记 `/run/agent-init/ready`，绑定 `127.0.0.1:893` 出口代理（初始为 default-deny，等待控制面 `SyncBrowserPolicy` 下发有效策略前拒绝出网与输入），初始化单一 `boot_id`、单一 `Actions` 表与单一进程内 `tokio::sync::Mutex` 桌面锁。
   - 实现 `ObserveUi`（Computer 抓屏与 Browser 截图均直接输出原始 PNG 字节，按 64 KiB 分块流式发送，每流最多排队 2 块，拿到一致帧后立即释放桌面锁；客户端断连时生产任务立即退出）。
2. **`spaced`（Guest）与 `spaced-host` 转发**：
   - 在 [spaced/guest/server/src/platform/unix/](../crates/l40_api/spaced/guest/server/src/platform/unix/mod.rs) 新增 `agent_ui.rs`，仅负责字段与截止时间校验、通过私有 UDS（校验对端 UID 为 `agentui`）转发到 `space-agent`，保留 vsock Host CID 校验；非 Linux 平台保持可编译且能力关闭。
   - 在 [meta.rs](../crates/l40_api/spaced/guest/server/src/platform/unix/meta.rs) 的 `current_wait_ready_response` 中，仅当受信安装标记 `/run/agent-init/ready` 存在且 `space-agent` UDS 就绪检查通过时，才在 `WaitReady` 中按实际支持分别声明 `Observe` 和 `Action`。只读镜像不能宣告写能力。
   - 在 `crates/l40_api/spaced/host/server/` 新增 `agent_ui.rs`（仿照 [filesystem.rs](../crates/l40_api/spaced/host/server/src/filesystem.rs)），转发前在同一连接执行 `authorize` 并保留 Host UDS 调用方鉴权（`HostAuthorizationLayer`）。
3. **原地升级 `agent-sandbox` 模板与启动脚本**：
   - 更新 [templates/firecracker/recipes/agent-sandbox.toml](../templates/firecracker/recipes/agent-sandbox.toml)：移除 `agent-browserd`、`agent-computerd`、`agent-guest-ctl` 拷贝步骤与原 `browserd`/`computerd` 两个 app；改为拷贝单个 `bin/space-agent` 与 `templates/firecracker/recipes/agent-sandbox/`，在 `set-runtime` 中合并为一个 `space-agent` app（以 `agentui` 运行，就绪探针改为 `space-agent --healthcheck` 检测私有 UDS，替代原 `curl :891/:892`）。
   - 同步更新 `templates/firecracker/recipes/agent-sandbox/` 下的 `install.sh`（仅安装 `/usr/local/bin/space-agent` 并赋予 `cap_net_bind_service`）、`init.sh`（移除 `/run/agentui/req` 与 `/run/agentui/resp` spool 目录，保留 `/run/agentui`、`Xauthority`、`ip_unprivileged_port_start=1024` 与 nftables 加载）、`launch`（合并为 `space-agent` 分支）与 `agent-sandbox.nft`（删除 `:891`、`:892` 规则，保留 `:9222` 与 `:893` 约束）。

**验收**：在本地 Docker 桌面容器与真实 Firecracker VM 中，由 `spaced-host` 经 vsock → `spaced` → UDS → `space-agent` 读取可解码 PNG；普通 `user` 访问 UDS 或尝试直连 `:9222`/`:893` 均被拒绝；中途断开读流后资源与并发许可立即回收，下次观察成功。

---

### M1.3　复用 Session 完成只读观察

按 [02 分步教程](m1/02-session.md) 实施。先让客户端从同一连接连续取得两张图，再接写操作。

1. 在 [公共模型](../crates/l20_domain/public/api/src/lib.rs) 扩展 ID 解析、kind、scope 和 schema 测试。补齐所有穷举分支。新增隐藏的控制面创建路由，保留现有 Attach 的路径与状态。不要放宽所有数据面路由的门禁规则。
2. 先处理 [数据库 kind 约束](../db/postgres/20261002070625_baseline.up.sql)。现表 CHECK 不接受 `agent_ui`。先收紧所有生产写入方为已验证的闭合枚举，再按存储规范单独迁移旧约束。Session 表仍归 [原 store](../crates/l30_storage/data/plane/session/store/src/lib.rs) 管理。创建时持久化带版本的 UI 配置和受信主体。回放创建键前再次核验同一主体和权限。
3. [ClusterApi](../proto/node/api/v1/cluster.proto) 复用 `ResolveDataPlaneSessionRoute`，UI 仅 Direct 传输且不触发自动唤醒。[数据面](../crates/l40_api/data/plane/server/src/native/websocket.rs) 复用 Attach，新增 `native/agent_ui.rs`。不走 SSE、proxy、进程绑定或命令游标。
4. 拟增内部 `AgentUiSessionControl`，在 [受保护的监听器](../crates/l40_api/control/plane/src/ingress_activation.rs) 注册，按方法限制服务身份。控制面签发短期操作许可，绑定已验证会话、主体、撤销代次、动作和当前路由。读取也逐次授权，故障时关闭操作。现有 [路由凭据](../crates/l20_domain/api/route/src/capability.rs) 继续限制节点和执行实例。

5. **节点层转发（`sbx-mgr` + `node-api`）**：
   - 在 [sbx/mgr/server/src/service/](../crates/l40_api/sbx/mgr/server/src/service/) 新增 `grpc_spaced_agent_ui.rs`，参考 [grpc_spaced_files.rs](../crates/l40_api/sbx/mgr/server/src/service/grpc_spaced_files.rs) 实现路由授权、连接 Host、`route_stream_identity_token` / `fence_status_stream` 身份围栏与并发 guard 释放。
   - 更新 [adapter.rs](../crates/l40_api/sbx/mgr/server/src/service/adapter.rs)、[spaced_bridge_policy.rs](../crates/l40_api/sbx/mgr/server/src/service/spaced_bridge_policy.rs)（全部 6 个 UI RPC 均要求 `RouteTokenRequired` + 独立工具许可校验，禁止透传白名单外 metadata）、[worker.rs](../crates/l40_api/node/api/server/src/worker.rs) 及所有模拟实现。
   - 在 [restart_handoff.rs](../crates/l40_api/node/api/server/src/restart_handoff.rs) 单独分类：`ObserveUi` / `GetUiStatus` / `GetUiReceipt` 仅允许在首条消息发出前且目标执行身份不变时重建；`ExecuteUiAction` / `CancelUiAction` / `SyncBrowserPolicy` 禁止传输层自动重放。
6. **短期 Ed25519 工具许可与共享封装**：
   - 沿用 [api/route 的 Ed25519 基础设施](../crates/l20_domain/api/route/src/ed25519.rs)，定义独立短期工具许可，绑定 `session_id`、会话和组织撤销代次、`org_id`、`principal`、`sandbox_id`、`execution_id`、`route_generation`、精确 RPC 名、`desktop_generation`、`policy_version`、规范化请求摘要、截止时间（写入时另绑定 `call_id` 与 `action_id`）。
   - `sbx-mgr` 收到请求后重新计算规范摘要并核对全部字段；普通 bridge route token 不能单独调用 UI，观察许可不能用于写入。

**验收**　仅一次创建与 Attach，连续两次观察返回两张完整图片。读权限不能点击。旧版命令和文件监视回归通过。未授权的 UI 请求不能进入 Guest。

---

### M1.4　PostgreSQL 共享存储、写状态机与恢复查询

1. **存储层与迁移（可与 M1.1–M1.3 并行推进）**：
   - 新建 `crates/l30_storage/agent/ui/store`（`pplx-space-agent-ui-store`），在 `Cargo.toml` 声明 `agent_tool_calls` 与 `agent_ui_gates` 归属并在 `ARCHITECTURE.toml` 添加 `[rules.layers.store_users]`。
   - 按 [db/README.md](../db/README.md) 生成 `db/postgres/<UTC>_agent_tool_calls.{up,down}.sql`。
   - 实现具名结果返回的事务方法，严格固定锁序（先锁 `agent_ui_gates` 再操作 `agent_tool_calls`），所有状态推进带原状态、版本、`desktop_generation` 与当前占用者条件：
     - `reserve_call`、`begin_dispatch`、`request_cancel`、`complete_call`、`mark_unknown`、`resolve_receipt`、`fence_desktop`、`get_call`、`list_pending_calls`（运维按年龄排查）。
   - 去重键保留期与脱敏摘要清理分离，M1 期间不自动删除未决或 `OUTCOME_UNKNOWN` 记录，沙箱删除时按审计保留策略清理。

2. **会话内查询和取消**。在 `AgentUiSessionControl` 上实现 `PrepareUiCall`、`BeginUiDispatch`、`CompleteUiCall`、`GetUiCall`、`CancelUiCall`。数据面将已认证连接上的帧映射到这些方法，禁止使用请求体指定的主体。查询结果先校验可见性再投递。

**验收**：使用真实 PostgreSQL 隔离夹具、两组独立数据库连接与同步屏障模拟双 API 副本，通过重复预留、同键异参、取消与派发竞争、完成与超时竞争、旧代回执迟到、组织隔离与权限撤销测试。

---

### M1.5　端到端写动作（Computer + Browser）、策略同步与崩溃追认

1. **接通全部控制与执行 RPC**：
   - 端到端接通 `GetUiStatus`、`SyncBrowserPolicy`、`ExecuteUiAction`、`GetUiReceipt`、`CancelUiAction`。
   - **出口策略同步**：控制面复用 [network_policy.rs](../crates/l40_api/control/plane/src/routes/public/network_policy.rs) 的逻辑读取沙箱有效 `NetworkPolicy` 与 `network_policy_generation`（若沙箱未配置策略则下发显式 default-deny 策略与基线版本），预检发现 `space-agent` 生效版本落后时先调 `SyncBrowserPolicy` 并在确认生效后再提交 `BeginToolDispatch`。策略未同步或代理异常时，**Computer 与 Browser 写动作一律拒绝**（因为 Computer 键鼠也能驱动浏览器访问网络）。
2. **`space-agent` 内单锁执行、围栏与取消**：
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
   - 执行任务由 `space-agent` `TaskTracker` 托管，客户端或上游流断开不得中断已登记动作的清理与回执落内存；后端 panic 显式记录为 `OutcomeUnknown`，严禁改写为成功或自动重试。
3. **Browser 默认隔离上下文**：
   - `space-agent` 为沙箱维护唯一的默认隔离 Chromium 上下文，按需延迟创建并在进程内存活；`navigate` 经 `:893` 强制执行出口策略与 Chromium 托管 `URLBlocklist`（拦截 `file://` 等本地协议）；`screenshot` 走 `ObserveUi` 流；`click` 校验 selector 长度后通过共享桌面锁串行执行。
   - Chromium 进程意外重启导致上下文失效时返回明确会话失效错误并推进状态，不静默回退到任意未知标签页。

**验收**：完整跑通第 3.5 节重连示例及故障注入测试（F01–F10、F12），使用双副本与同步屏障验证：在预留后、提交派发后丢许可、点击后丢回执、存回执后断连、API 落库后丢响应 5 个崩溃窗口下，页面外部计数恒 ≤ 1，且 Computer 与 Browser 并发请求绝不交错输入。

---

### M1.6　生命周期屏障与 Firecracker Smoke 验收

1. **挂起与快照前的冻结排空**：
   - 排查控制面所有显式挂起、空闲自动挂起与快照入口（`suspend_sandbox`、`idle_suspend`、`create_snapshot`、`checkpoint`）及 Host [meta.rs](../crates/l40_api/spaced/host/server/src/meta.rs) 的 `prepare_suspend` / `notify_resume`。
   - 在 `agent_ui_gates` 同一行上，将生命周期冻结标记 `frozen_for_lifecycle` 与 `begin_dispatch` 互斥：冻结先赢则阻止新派发，派发先赢则等待在途调用进入明确终态或证实排空后再进入 Host `PrepareSuspend`。无法证明桌面静止时拒绝生成可复用快照并记录原因（禁止仅凭 gRPC 流关闭判定静止）。
2. **恢复后的代次推进与旧代围栏**：
   - `pause/resume`（内存驻留）：校验原执行与连接健康后恢复接单，保留已确认调用记录。
   - `suspend/restore`（持久快照恢复）按以下顺序执行：
     1. 控制面单调递增 `agent_ui_gates.desktop_generation`，绑定新执行与路由身份，保留所有历史 `agent_tool_calls` 记录（不依赖可能随快照回滚的 Guest 时钟或 `boot_id`）。
     2. 经 `NotifyResume` 重连 vsock 并重新协商能力，检查 `space-agent` 就绪并重新同步 `NetworkPolicy`，原 `frame_id` 与旧工具许可全部失效。
     3. 遗留的 `PENDING` / `OUTCOME_UNKNOWN` 调用只按原执行证据核对；快照恢复回来的旧内存缓存若不能证明结果则保持 `OUTCOME_UNKNOWN`。确认旧运行实例已退役、旧派发不可能再次到达后，解除 `frozen_for_lifecycle` 允许新代次接收新键。
   - 保持 ECW 的 `pause → suspend`、`resume → restore` 语义映射不变。M1 继续禁用桌面沙箱克隆或回退至历史快照。
3. **更新与新增 Firecracker `space_smoke` 场景**：
   - 原地更新 [native_agent_sandbox_desktop_restore.py](../space_smoke/scenarios/native_agent_sandbox_desktop_restore.py)：将 `APPS` 由 `("xvfb", "wm", "browser", "browserd", "computerd")` 更新为 `("xvfb", "wm", "browser", "space-agent")`，同步验证 `space-agent` 启动顺序、工作负载 cgroup 限额与挂起恢复。
   - 按 [space_smoke/AGENTS.md](../space_smoke/AGENTS.md) 扩展 Native 客户端夹具并新增以下 3 个类型化 Python 场景（使用独立测试沙箱与不可变模板摘要，结束核验清理）：
     | 拟增场景 | 核心断言 |
     | --- | --- |
     | `native.agent_ui_observe` | Computer `observe` 与 Browser `screenshot` PNG 可解码、尺寸与摘要正确，越权与未开隐藏门禁被拒，断流后再次观察正常 |
     | `native.agent_ui_call_recovery` | Browser 导航（含出口策略放行/拦截）与 Computer 单击计数页；同键重放命中原 `call_id`、异参冲突、取消状态可查、计数恒为 1 |
     | `native.agent_ui_restore_fence` | 持久 `suspend/restore` 后 `desktop_generation` 递增、旧帧返回 `STALE_FRAME`、重新观察获得新帧可点击、已完成键重试不增加计数 |

#### 混合版本与回滚

拟采用 `SPACE_AGENT_UI_SESSIONS=off|observe|interact`，默认 `off`。另为已存在的会话保留仅查询和取消的恢复能力，禁用新写并不删除记录。客户端权限按请求模式、组织准入和各层实际支持取交集。

| 批次 | 实际执行 | 退出或回滚 |
| --- | --- | --- |
| R0 | 部署识别新 kind、ID、scope 的读端与校验写端，仍不创建 UI 行。验证旧管理 API 的列表与分页 | 旧读端不认识新行时不能提前写入 |
| R1 | 迁移 Session 约束，部署控制面、内部 API、数据面、Worker、Host 和模板，运行兼容矩阵 | 缺任一实际部署证据就保持关闭。旧 Guest 不扩权 |
| R2 | 仅对测试组织和模板摘要开启观察，再验证输入 | 发现异常就停新建与新派发，禁用写入，保留授权恢复通道 |
| R3 | 排空 WebSocket，旧许可过期且执行已确认停止后按需核对，保留未知隔离 | 回滚目标必须能解析仍存的 AgentUi 行、受理旧回执。不能解析就保留兼容服务。禁止删行解锁或带数据强行执行 down |

不要以同一版本合入替代先行部署。旧入口的依赖、回滚窗口与未决状态未核实前，不建议移除兼容性或批准切换。

## 5. 验证矩阵与交付清单

### 5.1 必测故障矩阵

| 编号 | 注入场景 | 必过断言 | 最低证据层 |
| --- | --- | --- | --- |
| **F01** | 双副本同时提交相同键与参数 | 同一 `call_id`，仅 1 次派发，外部计数为 1 | PG 双连接集成 + 真实桌面 |
| **F02** | 同键修改坐标、按钮、URL、selector 或跨工具提交 | 返回冲突，原调用不变，新增输入为 0 | API 集成 |
| **F03** | `reserve_call` 成功后、`begin_dispatch` 提交前崩溃 | 条件终止为 `NOT_DISPATCHED`，迟到旧持有者拿不到许可 | PG 双连接集成 |
| **F04** | `begin_dispatch` 已提交但许可响应丢失 | 接管副本视为可能已发且绝不重发；仅在 `space-agent` 确认阻止迟到派发或旧执行隔离后解锁 | API + 模拟节点 |
| **F05** | `space-agent` 点击后回执响应丢失，换第二个 Data Plane 副本重试 | 经 `GetUiReceipt` 追认原回执成功，或保持 `OUTCOME_UNKNOWN`，计数恒为 1 | 双副本 + 真实桌面 |
| **F06** | 取消先到、执行中取消、完成后取消 | 分别验证阻止迟到执行（计数 0）、等待清理保留真实效果、不覆盖已知终态 | `space-agent` + PG |
| **F07** | `Actions` 缓存驱逐、UUIDv7 超窗口、`space-agent` 进程重启换 `boot_id` | 缺匹配回执不重发，旧动作不能解锁新调用 | 可控时钟 + PG |
| **F08** | PNG 流乱序、超 4 MiB、截断、摘要不符、慢客户端或中途断开 | 不发送成功结束帧，客户端丢弃不完整的图片，内存有界，上游流与并发许可即时回收 | 流集成 + Docker/VM |
| **F09** | 画面像素/焦点变化、出口策略落后、代理不可用或路由换代 | 输入前拒绝，过时请求产生的新增输入为 0 | Xvfb / Chromium + VM |
| **F10** | 双客户端分别并发调用 Computer 与 Browser 写动作 | 进程内桌面锁保证严格串行，无交叉输入；并发查询/取消不被阻塞 | 真实 `space-agent` |
| **F11** | 动作进行中触发挂起/快照；恢复后重送旧键与旧帧 | 未静止时拒绝拍可复用快照；恢复后旧帧与旧许可失效，新帧可正常点击 | Firecracker |
| **F12** | 接入前身份不符、未开门禁、篡改签名或普通镜像 | 拒绝建立 UI 能力或操作，数据不泄漏，后端操作次数为 0 | 控制面 + 数据面 + 节点 |
| **F13** | 原创建键重试，或换主体重放创建键 | 同主体同参定位同一会话，撤销后不得刷新令牌，其他主体不能取得 attach 信息 | PG + 控制面 |
| **F14** | 错 scope、SSE、proxy、after_seq、非法 UI 帧、未 ready 即发输入 | 拒绝且未启动任何进程、未执行 UI 输入，原有会话种类无回归 | WebSocket 集成 |
| **F15** | 同一 WebSocket 连续截图，半帧断链、背压、错误摘要 | 仅完整帧交付，释放资源，重新观察不重放写入 | 流测试 + 实机 |
| **F16** | 两副本或多个会话操作同一桌面，ack 丢失后换会话 | 原键仍指向原调用，凭据或 Session 轮换不增加执行次数 | 双副本 + PG |
| **F17** | 已 Attach 时撤销、到期、组织收权或排空 | 停新派发、停止图像输出并关闭连接，已发动作仍能内部收尾。重连不自动执行 | 授权 + 排空集成 |
| **F18** | 休眠沙箱被创建或 Attach，旧会话恢复后再发旧帧 | 不触发 wake，旧帧和旧许可不能操作新代次 | Firecracker |
| **F19** | 新旧二进制混跑，数据库已存在 AgentUi 行 | 检查建表约束、会话列表、分页、撤销、恢复和回滚版本可读性 | 版本矩阵 |

### 5.2 验证命令入口

涉及拟增包名、测试目标或 smoke 场景的命令在对应阶段实现后才可运行。所有命令均从仓库根目录运行，按 PR 范围执行。依赖 Docker、PostgreSQL、KVM 与授权 bench 的测试结果在 PR 中分别注明运行环境。

**架构约束与核心工作区测试（Cargo + Bazel）**

```sh
cargo arch
cargo test --locked -p pplx-space-agent-ui-model -p pplx-space-agent-ui-store
cargo test --locked -p pplx-space-spaced-guest-protocol -p pplx-space-spaced-protocol
cargo test --locked -p pplx-space-spaced-guest-agent -p pplx-space-spaced-guest-server -p pplx-space-spaced-host-server
cargo test --locked -p pplx-space-public-api -p pplx-space-data-plane-sessions
cargo test --locked -p pplx-space-data-plane-session-store -p pplx-space-internal-api-server
cargo test --locked -p pplx-space-sbx-mgr -p pplx-space-node-api-server
cargo test --locked -p pplx-space-control-plane -p pplx-space-api -p pplx-space-data-plane-server
bazel test \
  //crates/l20_domain/agent/ui/model:unit_test \
  //crates/l20_domain/spaced/guest/protocol:unit_test \
  //crates/l20_domain/spaced/protocol:unit_test \
  //crates/l40_api/spaced/guest/agent:unit_test \
  //crates/l40_api/spaced/guest/server:unit_test \
  //crates/l40_api/spaced/host/server:unit_test
```

**无 KVM 的本地真实桌面 Docker 测试（`space-agent` 私有 UDS + Xvfb + Chromium + nftables）**

```sh
docker build -t space-agent-sandbox-dev \
  -f crates/l40_api/spaced/guest/agent/docker/Dockerfile .
AGENT_UI_E2E_DOCKER=1 cargo test --locked -p pplx-space-spaced-guest-agent \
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
- **性能记录**：在固定模板、VM 规格与静态测试页上，区分冷连接、热连接与恢复后首调用，记录首字节延迟、完整 PNG 延迟（p50/p95/p99）、单帧传输字节、`spaced`/`space-agent` 峰值内存以及单次写入的 PG 往返与锁等待时间，并区分工具执行耗时与传输耗时。

### 5.4 PR 评审检查单

- [ ] 分开记录创建、Attach、热连接操作和重连恢复的耗时与错误率，核对每次输入的派发次数、数据库往返、帧内存上限及慢客户端处理。
- [ ] 兼容性说明应覆盖持久 Session 行、旧列表读端、撤销、回滚版本和在途调用。
- [ ] 明确所属阶段（M1.0–M1.6）、变更 crate、proto 与 Bazel 目标，确认 `cargo arch` 全绿且 `initial_openapi_baseline.json` 未被破坏。
- [ ] 列出本阶段执行的测试命令、环境（纯单测 / PG / Docker / Firecracker）、结果及对应的 F01–F19 编号；未运行的依赖环境测试显式说明原因。
- [ ] 说明新增表与协议在正常滚动部署中的前向兼容性（旧非桌面 Guest 明确拒绝 UI，新增表不破坏存量读写）。
- [ ] 确认脱敏、日志红线、合成测试夹具安全（遵守 `space-public-review`）以及测试资源清理。
- [ ] M1 结项前给出两条可复现端到端演示证据：(1) Browser 导航 + 出口策略校验 + Computer 观察与单击 + 断线后双副本追认；(2) 持久挂起恢复后旧代拒绝与新帧操作。
