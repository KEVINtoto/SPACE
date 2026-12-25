# 02　复用现有 Session，从创建到同一连接的两张图

[01 · Guest](01-rust.md) · [总览与帧示例](../m1-agent-execution.md) · [03 · 动作和回执](03-api-store.md)

这是方案 B 改动最集中的 M1.3。先做 3.1 和 3.2，目标是让 Rust 认识新会话。再接数据库、控制面和 WebSocket。最后才用真实桌面。命令从仓库根目录运行。新增函数名都是建议，先用搜索确认没有重名。

## 3.1　拿已有类型练习

### 3.1.1　先跟踪已有会话，暂时不改文件

1. 在 [路由表](../../crates/l20_domain/public/api/src/routes.rs) 搜 `CREATE_FILE_WATCH_SESSION`，记下方法和路径。
2. 在 [创建处理器](../../crates/l40_api/control/plane/src/routes/public/sessions.rs) 搜 `create_file_watch_session`，跟到 `RouteSessionCreate`。对象里交给服务端保存的是配置和身份。
3. 进入 [共享创建逻辑](../../crates/l40_api/data/plane/sessions/src/lib.rs)，从 `new_for_kind` 跟到 `session_into_public`。找到响应里只有创建时才给出的 attach 信息。
4. 最后在 [WebSocket](../../crates/l40_api/data/plane/server/src/native/websocket.rs) 搜 `bridge_attached_session`。能指出服务端在哪里根据 kind 分流，就可以开始改枚举。

- [ ] 打开 [已有测试](../../crates/l20_domain/public/api/src/tests.rs)，搜索 `public_id_namespaces_round_trip_and_reject_wrong_prefixes`。先执行原测试。

```sh
cargo test --locked -p pplx-space-public-api --lib public_id_namespaces_round_trip_and_reject_wrong_prefixes
rg -n 'FileWatchSessionId|SessionKind::FileWatch|FileWatchConnect' crates/l20_domain/public/api/src
```

- [ ] 读下面的对照。模仿 FileWatch 的会话创建和解析。UI 只使用 WebSocket，不继承文件路径、观察器、SSE 或进程绑定。

| 在 Rust 中看到 | 代表什么 | 示例 |
| --- | --- | --- |
| `SessionKind` | 连接所属业务 | `AgentUi` |
| `DataPlaneSessionId` | 持久会话的带类型编号 | `ui_…` |
| `DataPlaneScope` | 此令牌可连接哪种会话 | `agent_ui:connect` |
| `request_id` | 本次连接中匹配一次请求与响应 | `r2` |
| `call_id` | 一次写入的持久编号 | 重连后仍可查询 |

## 3.2　先写会失败的测试，再逐个补 match

### 3.2.1　按编译器的顺序推进

先在原测试目录中添加下方测试。第一次只改类型和构造，第二次补 Display、FromStr，第三次加 scope。每次只编译公共 API 包。遇到以下提示优先处理第一条。

| 报错 | 检查 |
| --- | --- |
| `E0599` | `SessionKind` 和 `DataPlaneSessionId` 是两个不同枚举，是否都加了 AgentUi |
| `E0004` | 报错行是哪一个 match，按返回类型补分支，保留已有行为 |
| 生成的 ID 解析失败 | 逐个核对 `PREFIX`、Display、FromStr 与 `id_prefix` |
| 公共 schema 测试失败 | 对照测试生成的 pattern 和原契约，避免将 UI 归为 Process |

- [ ] 在同一测试文件中加入以下测试。首次编译提示未定义 `AgentUi` 是预期结果。

```rust
#[test]
fn agent_ui_session_round_trip() {
    let kind = SessionKind::AgentUi;
    let id = DataPlaneSessionId::new_for_kind(kind);
    let wire = id.to_string();
    assert!(wire.starts_with("ui_"));
    assert_eq!(wire.parse::<DataPlaneSessionId>().unwrap(), id);
    assert_eq!(id.kind(), kind);
    assert_eq!(kind.as_str(), "agent_ui");
    assert_eq!(kind.connect_scope().as_str(), "agent_ui:connect");
    assert!(wire.parse::<ProcessSessionId>().is_err());
}
```

- [ ] 打开 [public/api/src/lib.rs](../../crates/l20_domain/public/api/src/lib.rs)，在相应现有代码附近逐个补齐。每个改动都保留旧分支。

| 搜索锚点 | 要加的内容 |
| --- | --- |
| `FILE_WATCH_SESSION_ID_PREFIX` | 新常量 `AGENT_UI_SESSION_ID_PREFIX`，值 `"ui_"` |
| `prefixed_uuid_type!(FileWatchSessionId` | `prefixed_uuid_type!(AgentUiSessionId, AGENT_UI_SESSION_ID_PREFIX);` |
| `enum DataPlaneSessionId` | `AgentUi(AgentUiSessionId)`，补 `new_for_kind`、`kind`、`as_uuid`、Display 和 FromStr |
| `wire_enum_open_schema!(SessionKind` | `AgentUi => "agent_ui"` 和 `id_prefix` 的映射 |
| `FileWatchConnect` | `AgentUiConnect => "agent_ui:connect"` 和 `connect_scope` 的映射 |

```sh
cargo test --locked -p pplx-space-public-api --lib agent_ui_session_round_trip
cargo test --locked -p pplx-space-public-api --lib
rg -n 'SessionKind::FileWatch|DataPlaneSessionId::FileWatch' crates
```

- [ ] [schema.rs](../../crates/l20_domain/public/api/src/schema.rs) 通过 `SessionKind::ALL` 生成通用 ID 正则。补通用 ID 可解析、命令专属字段拒绝 UI 前缀的测试。检查公共兼容基线，禁止重新生成冻结文件来消除失败。
- [ ] 新增枚举会使其他 crate 报 `E0004`。在每个穷举位置明确选择允许或拒绝。先用标准不支持错误占位，避免通配符把 UI 送进命令、SSE 或代理。合入前确保全部调用方能编译。

## 3.3　先解决会话落库

### 3.3.1　先复现旧约束

1. 打开 [存储测试](../../crates/l30_storage/data/plane/session/store/src/tests.rs)，复制 `inserted_sessions_read_back_with_their_process_bindings` 的数据库夹具初始化部分到拟增测试 `agent_ui_session_round_trip_pg`。
2. 复用 `new_session` 构造参数，填入新 kind、专用 scope、无端口和无进程的会话。用真实 store 的 `insert_session` 插入，再调用 `live_session`。迁移前预期是约束拒绝。若先发生外键错误，核对组织与沙箱夹具。
3. 新建迁移后用全新隔离库再跑同一测试。读取 ID 和 kind 必须等于原值，且未写入进程绑定。不要对运行中的服务执行 down。

```sh
cargo test --locked -p pplx-space-data-plane-session-store --lib agent_ui_session_round_trip_pg
```

### 3.3.2　再准备迁移

```sh
ls db/postgres | sort | tail
date -u +%Y%m%d%H%M%S
rg 'NewSession|insert_session' crates/l40_api/data/plane/sessions/src
```

确认时间戳晚于基线最大版本。up 和 down 使用同一时间戳。将“收紧写端”“调整约束”“打开创建开关”分成可独立部署的步骤。数据库前置条件见下方清单。

- [ ] 在 [基线迁移](../../db/postgres/20261002070625_baseline.up.sql) 搜 `data_plane_sessions_kind_check`，看到旧的五个值。再搜索后续迁移，确认目标数据库仍持有该约束。没有处理时首次 INSERT 就会失败。

```sh
rg -n 'data_plane_sessions_kind_check' db/postgres
rg -n 'NewSession \{|INSERT INTO data_plane_sessions' crates
```

- [ ] [原存储层](../../crates/l30_storage/data/plane/session/store/src/lib.rs) 的 `NewSession.kind` 当前是字符串。核查所有生产写入口，在存储边界收紧为闭合类型，绑定时才转为字符串。先上线已校验的写端和可读新 kind 的读端，开关关闭。
- [ ] 按 [数据库规则](../../db/README.md) 给原表新增独立迁移。满足所有写入点受限、原 CHECK 只列出枚举值等条件后再移除旧约束。不得编辑基线 SQL。回退迁移遇到原五种以外的行就拒绝恢复旧约束。做一条真实 PG 测试，验证升级、插入、列表、撤销和保留 UI 行时拒绝降级。
- [ ] 沿用 `adapter_state` 一个 JSONB 文档。先定义 `AgentUiAdapterState`，字段包含协议版本、授权模式、创建时的有效主体引用和桌面代次。由服务端生成，不能相信客户端提交的主体。兼容旧字段和未来新增字段，读改写保留未知值。可空的 `actor_user_id` 不能单独区分所有服务身份。不要保存令牌、动作参数或截图。

## 3.4　让 PublicSession 能正确返回 Attach 信息

### 3.4.1　先跑不连接数据库的 URL 测试

在 [会话测试文件](../../crates/l40_api/data/plane/sessions/src/tests.rs) 追加下面一项。先修 `attach_url` 和 `events_url`，再补 `token_transport`。该测试只构造 ID 和字符串。

```rust
#[test]
fn ui_only_advertises_attach() {
    let kind = SessionKind::AgentUi;
    let id = DataPlaneSessionId::new_for_kind(kind);
    let base = "https://dp.example/";
    assert_eq!(attach_url(base, id, kind), format!("https://dp.example/v1/sessions/{id}/attach"));
    assert_eq!(events_url(base, id, kind), None);
    assert!(token_transport(kind).contains(&DataPlaneTokenTransport::FirstFrame));
}
```

```sh
cargo test --locked -p pplx-space-data-plane-sessions --lib ui_only_advertises_attach
```

### 3.4.2　再测令牌回放

从已有 `idempotency_replay_reuses_session_and_mints_new_token` 派生三组测试。第一组只改主体，第二组设置过期，第三组先撤销再重试。全部拒绝下发新 token。测试失败时先看刷新 token 的时机，禁止将令牌内容写入日志。

- [ ] 在 [data/plane/sessions/src/lib.rs](../../crates/l40_api/data/plane/sessions/src/lib.rs) 依次找 `attach_url`、`events_url` 和 `token_transport`。加入 `AgentUi` 的 attach 与令牌传递分支，保持 `events_url` 为 `None`。复用已有 `session_into_public` 和到期计算。
- [ ] 在 [同包测试](../../crates/l40_api/data/plane/sessions/src/tests.rs) 的 `events_url_is_only_exposed_for_event_stream_sessions` 增加 UI。另加创建测试，断言 kind、scope、`attach.url`、`attach.token` 和 `expires_at`，禁止返回 `process_id` 或端口目标。
- [ ] 阅读 `PublicSessionStore::create_session`。当前同键回放可在 `admit()` 之前刷新 attach token。把 UI 的主体、授权模式、版本纳入创建指纹，在进入创建逻辑前核验访问权，并在刷新前核对存量会话绑定与撤销状态。测试同主体同参回放得到原会话，换主体、撤销或过期后拿不到新令牌。

```sh
cargo test --locked -p pplx-space-data-plane-sessions --lib events_url_is_only_exposed_for_event_stream_sessions
cargo test --locked -p pplx-space-data-plane-session-store -p pplx-space-data-plane-sessions
```

## 3.5　只加一个控制面入口

### 3.5.1　先定最小请求，再挂载

1. 在公共请求类型旁加 `CreateAgentUiSessionRequest` 和 `AgentUiMode`。请求仅含 `version: u8` 与 `mode`。先只接受版本 1，缺失 mode 默认 observe，未知字段拒绝。按相邻类型的 serde 和 schema feature 写 derive。
2. 在控制面测试中先请求未开放的组织，期望隐藏门禁 404。然后为测试组织打开门禁，发送下面正文并使用独立的创建幂等键。
3. 校验 201 响应的 kind、URL 和 scopes，同键同参再次请求应定位原会话。把 mode 改成 interact 并复用同一键，不得提升权限。
4. 只有前面通过后才实现下游 Attach。提交时同步更新测试替身和 Bazel 文件列表。

```json
{"version":1,"mode":"observe"}
```

### 3.5.2　按以下位置改代码

- [ ] 在 [routes.rs](../../crates/l20_domain/public/api/src/routes.rs) 替换本地的 `TOOL_CALL_COMPUTER` 和 `TOOL_CALL_BROWSER` 两行草稿。在现有 `native_operations!` 内添加下列声明。保留 `ATTACH_SESSION` 原定义。

```text
CREATE_AGENT_UI_SESSION = NativeOperation::new("/v1/sandboxes/{sandbox_id}/agent-ui-sessions", Post, "createAgentUiSession", IncubatingHidden);
```

- [ ] 在 [sessions.rs](../../crates/l40_api/control/plane/src/routes/public/sessions.rs) 找 `create_file_watch_session`，旁边新增 `create_agent_ui_session`。保留原生认证、`ensure_sandbox_owner`、创建键和 `RouteSessionCreate`。将 path、port 和 protocol 置空。请求体使用总览第 3.1 节，拒绝未知版本、未获权限和未就绪沙箱。响应 `201 + Json<PublicSession>`。
- [ ] 在 [public/mod.rs](../../crates/l40_api/control/plane/src/routes/public/mod.rs) 仿照 `CREATE_FILE_WATCH_SESSION` 注册。同步 API schema、隐藏门禁、owner scope、客户端与测试。核对 [mirror.rs](../../crates/l40_api/control/plane/src/routes/mirror.rs) 的创建分发。未开通组织获隐藏路由的标准 404。不要调整全局数据面隐藏路由规则。

```sh
rg -n 'CREATE_FILE_WATCH_SESSION|create_file_watch_session' crates/l40_api/control/plane
cargo check --locked --tests -p pplx-space-control-plane -p pplx-space-api
```

## 3.6　让 Attach 不会悄悄唤醒机器

### 3.6.1　在调用 wake 之前加一个可测的判断

1. 在 [现有路由测试](../../crates/l40_api/internal/api/server/src/data_plane_sessions/tests.rs) 搜 `sandbox_runtime_access_marks_wake_paths_retryable`。保留它对旧服务的预期。
2. 在路由解析模块提取只接收 kind 和生命周期状态的判断函数，先测下表，再接到授权完成后的路径。以存储行解析出的 kind 为准。
3. 接上模拟的 activation 服务。对每行检查是否调用了 `queue_implicit_wake`，避免只断言 HTTP 错误。

| 输入 | 路由结果 | 唤醒次数 |
| --- | --- | --- |
| 有权的 UI，running 且路由有效 | 返回 Direct | 0 |
| 有权的 UI，paused / stopped / suspended | 明确返回当前不可用 | 0 |
| 令牌已撤销 | 拒绝，不返回目标地址 | 0 |
| 旧 Process 首次连接 | 与原测试相同 | 按原策略 |

```sh
cargo test --locked -p pplx-space-internal-api-server --lib data_plane_sessions
```

- [ ] 打开 [session_route.rs](../../crates/l40_api/internal/api/server/src/data_plane_sessions/session_route.rs)。先跟 `validate_attach_authorization`、`waiting_activity`、`implicit_wake_queued`。UI 当前若落入默认分支会按 Access 处理。**仅改活动类型仍会进入唤醒逻辑。**
- [ ] 认证后检查实际 kind、会话和组织撤销代次、目标执行、桌面代次以及 running 状态。在任何调用自动唤醒之前为 UI 返回明确的不可用状态。拒绝 ServicePortIngress。补停机和挂起用例，断言模拟唤醒接口的调用次数为 0。
- [ ] [native.rs](../../crates/l40_api/data/plane/server/src/native.rs) 的 `resolve_session_route_with_cache` 可命中缓存。UI 首版在 Attach 强制走新鲜授权，逐操作另走控制面复核。确认 [cluster.proto](../../proto/node/api/v1/cluster.proto) 的 `ResolveDataPlaneSessionRoute` 已有字段，不重复定义相同请求。检查 [撤销处理](../../crates/l40_api/internal/api/server/src/data_plane_sessions/revocation.rs)。

## 3.7　把现有连接交给 UI

### 3.7.1　先只让假客户端收到 ready

1. 在 `native.rs` 声明 `mod agent_ui;`，新建 `native/agent_ui.rs`。从 `bridge_attached_session` 的实参推导桥接函数签名。不要再创建 listener。
2. 在现有 kind 的 match 中为 AgentUi 单独分支，传递原 socket、state 和已验证的 attached。函数内部先接测试替身，生产分支未配置时明确拒绝。
3. 用 [已有数据面测试](../../crates/l40_api/data/plane/server/src/native/tests.rs) 的握手夹具，断言顺序恰好一次 attached、一次 ui_ready。收到两次 attached 通常意味着重复发送了通用消息。
4. 提交一个只读请求，替身直接返回静态帧。在响应读取器中区分 Text 和 Binary，禁止把二进制帧送进 JSON 解析。

- [ ] 打开 [websocket.rs](../../crates/l40_api/data/plane/server/src/native/websocket.rs)，跟读 `attach_session → handle_socket → authenticate_native_socket → bridge_attached_session`。前几步已处理凭据、租户、排空、并发许可及通用 `attached` 消息。保留这些步骤。UI 只新增一个分支，转入拟建 `native/agent_ui.rs` 的 `bridge_agent_ui_session`。
- [ ] 参考 `bridge_file_watch_session` 的关闭处理。不要调用 `process_start_request`、`spaced_start_process`、`BindDataPlaneSessionProcess`。保留连接与撤销 guard 至桥接退出。拒绝 `after_seq`、`events`、`proxy`、stdin、resize、signal。为现有会话回归测试保留原有响应。
- [ ] 在测试中先用假的 UI 后端。收到 `attached` 后授权成功才发 `ui_ready`。拿总览第 3.2 节的 `r2` 单独跑两次，第二次改请求编号。断言一次 Attach、两次观察、零次启动进程。

## 3.8　一个读任务，一个写任务

### 3.8.1　按消息分支写读循环

| 当前状态 | 收到 | 处理 |
| --- | --- | --- |
| 等待 ready | 普通动作 | 协议拒绝，不启动任务 |
| 空闲 | `ui_call` | 校验字段和权限，记录 request_id，启动一个任务 |
| 忙 | 第二次普通操作 | 立即返回 UI_BUSY，第一项保持运行 |
| 忙 | `get_receipt` 或 `cancel` | 送入受限控制通道，读循环保持可用 |
| 任意 | 连接失效 | 关闭投递，释放观察流，保留写任务收尾 |

先写一个测试让第一个请求在屏障前停住，再送第二个。必须在释放屏障前收到忙响应。若测试超时，检查是否在读取分支直接等待了整个后端操作。最后把输出统一交给一个 writer，禁止多个任务直接写同一 socket。

- [ ] 为 UI 连接定义 `AwaitReady → Idle → Busy → Idle` 和 `Closing`。控制帧解析放在 UI 分支内，复用通用心跳与关闭。不要让 `Process` 接收 UI 帧。用 `tokio::select!` 等待输入、普通任务结束、撤销、到期及关停。阻塞式等待执行器会挡住取消消息。
- [ ] 消息按总览第 3.2 节编码。普通操作忙时退回 `UI_BUSY`，单独给 `get_receipt` 和 `cancel` 留有界控制通道。唯一写任务按顺序发送 `ui_frame`、二进制块和 `ui_frame_end`。数据队列最多两块，写超时关闭。若当前操作为写入，断线只停止客户端投递，继续核对原结果。
- [ ] 增加三条测试。慢客户端不会无限积累字节。PNG 断在中间时客户端不会交付半帧。另一个操作处于等待时仍能处理查回执消息。

## 3.9　把假后端换成 Worker

### 3.9.1　逐层替换测试替身

```sh
rg -n 'SpacedReadRequest|rpc SpacedRead' proto/node/api/v1 proto/sandbox/manager/v1
rg -n 'SpacedReadStream|fn spaced_read|SpacedRpc::Read' crates/l40_api
```

1. 对照 `SpacedReadRequest` 新建观察包装消息，两份 proto 显式导入新消息。只生成一份请求类型。
2. 在 adapter 指定流关联类型，在管理器方法调用 Host 前校验身份。Worker 复用现有节点客户端和流配额。
3. 先只接状态和观察。授权失败时替身计数为 0，成功时两次观察为 2。中间改变路由，后续旧流必须中止。
4. 最后接权限服务及实际 Worker。只有身份相同且尚未返回首项的读取才允许重建。任何输入都不能套用读取重试宏。

- [ ] 扩展 [manager.proto](../../proto/sandbox/manager/v1/manager.proto) 和 [worker.proto](../../proto/node/api/v1/worker.proto)，参考 `SpacedRead` 定义 `SpacedObserveUi`。同步 [Worker](../../crates/l40_api/node/api/server/src/worker.rs)、[adapter](../../crates/l40_api/sbx/mgr/server/src/service/adapter.rs)、[RPC 权限表](../../crates/l40_api/sbx/mgr/server/src/service/spaced_bridge_policy.rs)、生成目标与服务替身。流身份变化时终止旧流。
- [ ] 从 [内部监听器](../../crates/l40_api/control/plane/src/ingress_activation.rs) 注册拟增 `AgentUiSessionControl`，按 [服务认证](../../crates/l40_api/rpc/auth/src/k8s.rs) 约束调用者。先实现 `PrepareUiCall` 的只读分支。根据受信会话恢复身份，核实 scope、撤销、策略与桌面代次，签发短期精确许可。节点校验路由与操作许可后再转发。
- [ ] 通过真实 Worker 复跑 3.7 和 3.8。撤销连接后重复观察应失败。若只通过假后端，暂时不要勾选真实读取。

```sh
cargo check --locked --tests -p pplx-space-internal-api-server -p pplx-space-data-plane-server
cargo test --locked -p pplx-space-sbx-mgr -p pplx-space-node-api-server
cargo test --locked -p pplx-space-control-plane -p pplx-space-data-plane-server
```

**阶段终点**　同一条 WebSocket 观察两次，无需第二次创建会话。未获写权限时点击后端调用次数为 0。接下来进入 [03](03-api-store.md)。
