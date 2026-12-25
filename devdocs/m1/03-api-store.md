# 03　一次连接可以发很多动作，一次点击只能派发一次

[02 · Session](02-session.md) · [总览与协议](../m1-agent-execution.md) · [04 · 故障与发布](04-actions.md)

M1.4–M1.5。先用纯 Rust 模拟，之后才接 PostgreSQL。测试用本地计数页，浏览器只访问受控测试资源。

## 4.1　先分清三种重试

### 4.1.1　用两次连接画出键的作用域

1. 打开 [新模型](../../crates/l20_domain/spaced/guest/ui/model/src/lib.rs)，对照 `ToolCallId` 和 `ActionId`。新建 `src/call.rs` 并在 lib.rs 声明 `pub mod call;`。
2. 在测试中用两个元组模拟同一个人从不同连接提交请求。把组织、有效主体、sandbox 和 K 放进查重键，连接、request_id 单独保存。
3. 先用 `HashMap::entry` 的 `or_insert_with(ToolCallId::generate)` 模拟查重。第二次取出的 C 必须相同。把主体换掉应得到不同的键。这个练习只验证作用域。
4. 另写测试比较规范参数。换连接不冲突，换目标、预期桌面代次、selector 或坐标会冲突。持久摘要采用总览约定的版本和密钥，禁止将 Rust 的默认散列当作数据库指纹。

- [ ] 把下面的例子写成测试输入。假设组织、授权主体和沙箱相同，操作参数没有变化。

| 请求 | 第一次 | 重试 | 必须发生的事 |
| --- | --- | --- | --- |
| HTTP 创建会话 | 创建键 S，得到会话 A | 仍用 S | 会话有效且仍有权限时找回 A，取得新的 attach 信息 |
| WebSocket 断开 | A 上的 `r3` 发点击，写入键 K | 重连后用 `r9` 查 K | 得到原调用 C，无第二次点击 |
| 会话已结束 | A 不再可用 | 获得授权后用新创建键建 B，查 K | 仍定位 C，不能因为 Session 不同再派发 |

- [ ] 写一个失败用例。同一个 K 把坐标从 320 改成 321，或改为浏览器导航，必须冲突。如果在指纹里放入 `session_id` 或 `request_id`，正常重连就会发生误判。

## 4.2　先在临时目录跑两个 Rust 测试

### 4.2.1　按红绿测试法移植

1. 先在临时文件跑下方代码，不改 workspace。然后故意加一条 `(Unknown, Send) => Some(Pending)`，确认第一个测试会失败。删除这条分支。
2. 将 enum 和 next 放进 `call.rs`。测试放到 `src/call/tests.rs`，使用 `use super::*;`，在 `call.rs` 声明 `#[cfg(test)] mod tests;`。
3. 把示例里的 Done 拆成 Succeeded、Failed、Cancelled。三个终态分别加一条测试，迟到的 Disconnect 和 Send 均不得改变终态。将 NotSent 映射到 NOT_DISPATCHED。
4. 用下面命令只执行该模块。若 0 个测试，核对 lib.rs 和 call.rs 两层模块声明。

```sh
cargo test --locked -p pplx-space-spaced-guest-ui-model --lib call::tests
```

### 4.2.2　可直接运行的最小示例

- [ ] 新建 `m1_state.rs`。这是教学用的状态子集。用 `None` 表示当前事件没有取得推进权。

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State { Reserved, Pending, Unknown, Done, NotSent }

#[derive(Clone, Copy)]
enum Event { Send, Disconnect, Verified, CancelBeforeSend }

fn next(s: State, e: Event) -> Option<State> {
    use Event::*;
    use State::*;
    match (s, e) {
        (Reserved, Send) => Some(Pending),
        (Reserved, CancelBeforeSend) => Some(NotSent),
        (Pending, Disconnect) => Some(Unknown),
        (Pending | Unknown, Verified) => Some(Done),
        _ => None,
    }
}

#[test]
fn reattach_never_grants_a_second_send() {
    use Event::*;
    use State::*;
    assert_eq!(next(Reserved, Send), Some(Pending));
    assert_eq!(next(Pending, Disconnect), Some(Unknown));
    assert_eq!(next(Unknown, Send), None);
    assert_eq!(next(Unknown, Verified), Some(Done));
    assert_eq!(next(Done, Send), None);
}

#[test]
fn cancel_before_send_prevents_late_dispatch() {
    use Event::*;
    use State::*;
    assert_eq!(next(Reserved, CancelBeforeSend), Some(NotSent));
    assert_eq!(next(NotSent, Send), None);
    assert_eq!(next(Pending, CancelBeforeSend), None);
}
```

```sh
rustc --edition 2024 --test m1_state.rs -o m1_state_test
./m1_state_test
```

- [ ] 预期两个测试通过。把例子迁到 `crates/l20_domain/spaced/guest/ui/model` 时按照总览 3.4 补齐成功、失败和取消。`Disconnect` 仅表示回执确实无法确认。单纯换 WebSocket 不能覆盖已经提交的终态。

## 4.3　让两台数据面竞争同一个动作

### 4.3.1　搭出 store 骨架

```sh
mkdir -p crates/l30_storage/agent/ui/store/src
rg -n 'store_users|public-operation-store|data-plane-session-store' ARCHITECTURE.toml
rg -n 'metadata.space.state|postgres|dependencies' crates/l30_storage/data/plane/session/store/Cargo.toml
```

1. 用 [已有存储清单](../../crates/l30_storage/data/plane/session/store/Cargo.toml) 的包头建新 Cargo.toml，包名 `pplx-space-agent-ui-store`。把所有权换成下面两表，禁止复制原表。根清单登记 member 和 path dependency。
2. 先建 `src/lib.rs`、`src/calls.rs`、`src/gates.rs`、`src/tests.rs`，分别声明模块。按现有 store 登记 Bazel 的 lib 与 unit_test，测试夹具只进测试依赖。先跑 `cargo check -p pplx-space-agent-ui-store`。
3. 在 ARCHITECTURE.toml 的 store_users 中只登记实际调用者。数据面通过内部 RPC 访问。跑 `cargo arch` 排查路径、所有权和依赖方向。

```toml
[package.metadata.space.state]
postgres = ["agent_tool_calls", "agent_ui_gates"]
```

### 4.3.2　分两步写迁移

1. 参考 [db/README.md](../../db/README.md) 获取大于基线的 UTC 版本。先建桌面表，主键为实际 sandbox ID。增加代次、冻结标志、占用者和版本。没有占用者时允许 NULL。
2. 调用表先放调用 ID 主键、组织、主体、沙箱、键摘要、指纹、状态与版本。再加可空动作 ID、执行身份、boot、截止时间、取消标记和结果。预留阶段尚未派发，不能强制已有动作 ID。
3. 给作用域和键摘要建组合唯一约束，给动作 ID 建唯一约束。用普通索引按状态与更新时间查询。普通状态集合由写入类型限制。配置和摘要使用各自有类型的 JSONB 文档。
4. 在隔离 PG 夹具创建两条不同 Session 的同键记录，断言唯一约束有效。测试降级时有未决数据必须拒绝破坏性回退。

### 4.3.3　先实现一次竞争

在 `calls.rs` 写 `begin_dispatch`。先锁住相应桌面行并校验占用者、代次和冻结状态，再使用下列条件更新思路。参数名以你的迁移为准。所有 SQL 都写在 store 内。

```sql
UPDATE agent_tool_calls
SET status = $1, action_id = $2, version = version + 1
WHERE call_id = $3 AND status = $4 AND version = $5
  AND desktop_generation = $6
RETURNING call_id, action_id, version
```

分别绑定 Pending、新动作 ID、原调用 ID、Reserved、读取版本和实际代次。返回 0 行时读取现态。拿到一行也要等事务成功提交后才能派发。调用端不能凭一份旧快照直接发送。

### 4.3.4　逐个补足剩余方法

- [ ] 查看 [Session store](../../crates/l30_storage/data/plane/session/store/src/lib.rs) 和 [现有幂等存储](../../crates/l30_storage/public/operation/store/src/idempotency.rs)。Session 可能过期或清理，所以不能只把动作存入 `adapter_state`，也不能让删会话级联删除回执。
- [ ] 拟建 `crates/l30_storage/agent/ui/store`，先声明表所有权、使用者、Cargo 和 Bazel 目标，再按 [数据库说明](../../db/README.md) 添加独立迁移。两张表的字段及约束见总览 3.4。可记录原 `session_id` 便于追踪，去重作用域只包含组织、有效主体、沙箱和写键摘要。桌面占用按沙箱共享。
- [ ] 按表格顺序实现 store 方法。每写一个先用隔离 PG 夹具跑一条测试。每次先锁桌面，再核实调用版本和占用者。不要在事务里等待 RPC 或 WebSocket。

| 方法 | 用两个独立连接验证 |
| --- | --- |
| `reserve_call` | 同键并发只建一条 C，异参冲突，忙时老键仍可查 |
| `begin_dispatch` | 同一版本竞争只允许一次 Reserved → Pending。只有提交成功的胜者获得动作 ID 和派发权 |
| `request_cancel` | 取消先完成就不能发出。派发先完成只能登记取消请求 |
| `mark_unknown` | 失去回执后保留桌面占用。超时不自动放行 |
| `complete_call` / `resolve_receipt` | 原回执重复两次只释放一次。错 boot、错代次或迟到结果不得释放新占用 |
| `get_call` / `fence_desktop` | 新会话查到旧调用，错主体看不到，旧动作不能影响已换代桌面 |

```sh
cargo arch
cargo test --locked -p pplx-space-spaced-guest-ui-model -p pplx-space-agent-ui-store
```

## 4.4　把控制帧接到内部服务

### 4.4.1　先连一条查询，再放开写入

1. 在 02 增加的内部协议定义 `GetUiCall`。查询键用 `oneof`，传 call_id 或写键，两者都没有时拒绝。由控制面解析受信主体，store 查找原记录。
2. 从 WebSocket 发下例，假后端先返回一条已知终态。再把主体换掉，确保结果不会透出另一用户的数据。

```json
{"type":"get_receipt","request_id":"r9","idempotency_key":"click-1"}
```

3. 再接取消，最后接 Prepare、Begin 和 Complete。每接一个方法都检查服务端调用者身份白名单、生成代码、模拟服务与错误映射。
4. 写一个假 Worker，在真正执行入口累加计数。同键同参并发两次必须只增加 1。先检查数据库争用结果，再检查是否错误地对两条返回分支都调用了 Worker。

```sh
cargo check --locked --tests -p pplx-space-control-plane -p pplx-space-data-plane-server
```

- [ ] 在 02 的 `AgentUiSessionControl` 中逐步接入以下调用。数据面从认证结果取得会话，控制面从存储恢复主体。拒绝客户端传入组织、内部节点、boot 或签名许可。

| 客户端消息 | 内部操作 | 返回 |
| --- | --- | --- |
| 写入 `ui_call` | `PrepareUiCall` 先校验并查重，首次调用才预留 | `ui_accepted` 携 C，或原调用状态 |
| `get_receipt` | `GetUiCall` 接受 C 或 K，二选一 | `ui_receipt` 含状态，必要时按原身份做有界核对 |
| `cancel` | `CancelUiCall` 先登记并确认是否已发 | 当前状态，无法确认时保持占用 |
| 仅内部派发 | `BeginUiDispatch` 提交后返回限定操作许可 | 唯一执行者调 Worker |
| 仅内部完成 | `CompleteUiCall` 校验原身份及回执 | 提交后再推送终态 |

- [ ] 复用既有 Session store 做存量权限校验，跨 store 一致性依照仓库事务协调边界实现。用屏障让撤销与 `begin_dispatch` 竞争。撤销先提交时不允许发放许可。许可先提交时继续核对在途动作。客户端侧没有伪造完成或指定运行身份的接口。
- [ ] 向假执行器发起一次点击，丢弃数据面的响应接收端。任务仍要收尾。数据面进程若整个退出，下一副本仅能查原回执。确认数据库更新 0 行或提交结果不确定时绝不发送动作。

## 5.1　先接 Guest 查询和取消

### 5.1.1　按返回类型逐项匹配

打开 [现有注册表](../../agent-execution/crates/guest-ctl/src/service/actions.rs) 或 01 迁移后的 `actions.rs`。先用模拟 ID 写四个查询用例。把查询后的处理放在锁外。

| lookup | 写回控制面的结果 | 不能做的事 |
| --- | --- | --- |
| Running | 仍在处理 | 不调用 cancel 充当查询 |
| Finished | 验证身份并解析实际结果 | 不能统一当成成功 |
| Evicted | 未知并维持隔离 | 不重新启动 |
| Unknown | 等待核对或确认取消 | 不生成新 ID |

先让取消在 start 前到，再在执行中触发一次，最后对完成的动作取消。三种情况的后端次数分别应为 0、最多 1、保持不变。

- [ ] 按 01 中 `GetUiStatus` 的生成和转发路径补 `GetUiReceipt`、`CancelUiAction`。在 `space-agent` 里先校验原动作身份，短暂取得 Actions 锁，读取 `lookup` 后释放，锁外再等待结果。
- [ ] 查询只读。取消先到时占用 ID，执行中取消等待输入清理，完成后取消原样返回。收到 `Finished` 还要读结果码。过期、驱逐、未找到、旧代或清理无法确认均不证明动作没有发生。重试不能调用 `start` 来探测。

## 5.2　输入前确认出网策略

### 5.2.1　先用两个版本号模拟策略切换

1. 在 [当前策略实现](../../crates/l40_api/control/plane/src/routes/public/network_policy.rs) 找有效策略和版本生成位置。测试固定版本 7，Guest 仍是 6。
2. 预检读取状态，发现不一致后由受信服务下发。确认返回 7 才继续。注入代理失败和回复过期，逐次断言没有输入。
3. 在预检成功与拿锁之间改为 8，验证旧许可不能按版本 7 继续输入。测试替身通过后才接真实代理。

- [ ] 补 `SyncBrowserPolicy`。控制面从 [网络策略实现](../../crates/l40_api/control/plane/src/routes/public/network_policy.rs) 取得沙箱实际策略及版本。只有受信路径能更新。确认本地 `:893` 代理应用新版本后再继续。Computer 能操作浏览器，因此也要校验策略。
- [ ] 代理未启动、版本落后、策略拒绝三种情况下，假执行器点击数都应为 0。策略更新和输入共享同一桌面锁，禁止持锁等待需要同一把锁的更新操作。

## 5.3　接入真实 Computer 点击

### 5.3.1　只实现一个输入分支

1. 用 02 取得真实 `frame_id`，下面的编号和坐标仅适用于合成测试页面。
2. 在 UI 解析模块转为强类型 Click。必须校验按钮、坐标、帧 ID 与桌面代次。给错误请求写单测，断言后端计数为零。

```json
{"type":"ui_call","request_id":"r3","tool":"computer","action":"click","button":"left","x":320,"y":240,"expected_frame_id":"frame_42_7","expected_desktop_generation":12,"idempotency_key":"click-1"}
```

3. 在 01 迁移后的 `computer/capture.rs` 找 `validate_points`，在 `computer/frame.rs` 找 `History::check`。拿桌面锁后重新采样并做严格校验。让测试页面移动按钮，旧帧必须被拒。
4. 恢复静态画面，重新观察，用新键提交。先收到 accepted，再收到可信终态。立即用同键原参数和不同 request_id 重试，断言页面仍只增加 1。

- [ ] `ExecuteUiAction` 首先只开放严格单击。请求引用最近一次 Computer 观察得到的 `frame_id` 和 `desktop_generation`。原始帧内容在客户端验完摘要后才用于选点。
- [ ] 确认 Session 允许写入、可信模板和当前连接具有 Action 能力。节点核对路由、许可、动作摘要及截止时间。进入 Guest 后调用 `Actions::start`。仅 `Started` 执行。取得桌面锁后再查取消、代次、策略、焦点、帧历史、像素和坐标。
- [ ] 用 `TaskTracker` 托管任务，完成按键释放、回执保存和锁释放，再报告结果。取消和查回执不争抢桌面执行锁。动作 panic 或实际点击后结果无法确认，返回 `OUTCOME_UNKNOWN`。普通截图失败不能改变已经提交的点击状态。

## 5.4　在同一 WebSocket 接 Browser

### 5.4.1　按导航、观察、点击的次序联调

1. 测试页准备一个固定按钮 `#submit` 和页面外的计数器。配置仅允许测试域名的出网策略。
2. 用 browser / navigate 与独立写键导航。等终态成功后发 browser / screenshot，核对图像。不要用浏览器截图 ID 当作 Computer 的基线。
3. 用 browser / click 传 selector，换一个写键。在相同请求上重复一次，再切另一条 Session 重试。两次复查均返回原调用。
4. 让两个客户端同时竞争同一桌面。保存进入和离开后端的时间区间，断言无交叠。替换网页上下文后确认旧绑定失效。

- [ ] 从总览 3.2 拿 `navigate` 的 JSON。在同一 `space-agent` 内使用默认隔离上下文，只访问合成测试页。导航和选择器点击都是写动作，使用各自独立的键。截图走 `ObserveUi`。不接受任意 CDP 方法。
- [ ] 在一条连接上连续完成导航、Browser 截图、Computer 观察和点击。在另一条授权连接发 Browser 点击，断言两次真实输入执行区间没有重叠。模拟 Chromium 重启，旧上下文要显式失效。
- [ ] 不要在此时开放真实用户写入。保存 F01–F10 的结果，继续 [04](04-actions.md) 验证重连、恢复和回滚。
