# 04　断线、撤销、恢复和回滚演练

[03 · 写入状态机](03-api-store.md) · [总览与故障编号](../m1-agent-execution.md)

M1.6 的第一条演示要证明创建一次会话就能操作整个桌面。第二条演示要证明换了连接或会话也不会重复点击。以下用例待实现，所有输入来自本地合成页。

## 6.1　先写一个最小客户端测试

### 6.1.1　搭建可重复的测试夹具

1. 在 [native/tests.rs](../../crates/l40_api/data/plane/server/src/native/tests.rs) 搜 `client_close_during_open_drops_the_open`，先看它如何控制连接结束。新建相邻测试模块 `native/tests/agent_ui.rs`，在 tests.rs 登记 `mod agent_ui;`，同步测试目标 srcs。
2. 创建本地假 Worker，分别记录 `observe_count`、`input_count`、`process_count`。返回固定图片和可控的动作结果。先测试握手，之后再使用计数器。
3. 将读取拆成 `expect_text`、`read_png`、`expect_receipt` 三个辅助函数。每次读取都有超时。按 request_id 匹配控制消息，避免误将穿插的心跳或取消回复当作图片结束。
4. 先写 `observe_twice_one_attach`，只检查一次 Attach、两次观察、零次进程启动。再写 `read_only_denies_click` 和 `truncated_png_is_discarded`，最后再连接真实浏览器。

```sh
cargo test --locked -p pplx-space-data-plane-server --lib observe_twice_one_attach
```

### 6.1.2　逐条检查握手和真实动作

- [ ] 在 [数据面测试目录](../../crates/l40_api/data/plane/server/src/native/) 查现有 WebSocket 测试客户端。在 [会话测试](../../crates/l40_api/data/plane/sessions/src/tests.rs) 查 `idempotency_replay_reuses_session_and_mints_new_token`。复用连接和测试夹具，先用模拟 Worker。
- [ ] 从总览 3.1 创建一次 `interact` 会话。检查 `kind`、scope、attach 地址和 `events_url`。用返回的 attach 信息建立 WebSocket，等待 `attached` 和 `ui_ready`。分别试错 token、错 scope、错误入口和未开门禁，断言均无法控制桌面。
- [ ] 按总览 3.2 的样例发送 `navigate`，等成功回执，再依次发 `screenshot`、`observe`、`click`。每次收图必须等长度、摘要和结束消息都确认，才能使用帧。断言一条连接、零个新增命令进程、一次外部点击。
- [ ] 把一张 PNG 拆成多块，模拟乱序、断链、摘要错误、客户端停止读取。两次截图间不能串帧，下一条连接仍能观察。读模式下拒绝导航与点击。

## 6.2　用屏障制造可重复的断线

### 6.2.1　先学会稳定地停在点击和回复之间

在上一步的测试模块放入这个最小练习。两个信号的用途不同。第一个向测试报告已发生副作用，第二个允许后端继续写回执。丢弃响应接收端模拟客户端离开。

```rust
#[tokio::test]
async fn disconnect_after_effect() {
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
    use tokio::sync::oneshot;
    use tokio::time::{timeout, Duration};

    let count = Arc::new(AtomicUsize::new(0));
    let worker_count = count.clone();
    let (clicked, seen) = oneshot::channel();
    let (resume, wait) = oneshot::channel();
    let (reply, client) = oneshot::channel();
    let task = tokio::spawn(async move {
        worker_count.fetch_add(1, Ordering::SeqCst);
        clicked.send(()).unwrap();
        wait.await.unwrap();
        reply.send("done").is_err()
    });
    let budget = Duration::from_secs(3);
    timeout(budget, seen).await.unwrap().unwrap();
    drop(client);
    resume.send(()).unwrap();
    assert!(timeout(budget, task).await.unwrap().unwrap());
    assert_eq!(count.load(Ordering::SeqCst), 1);
}
```

```sh
cargo test --locked -p pplx-space-data-plane-server --lib disconnect_after_effect
```

这只证明能控制故障位置。将计数器放进假 Worker 的执行方法，通知点放到实际输入之后，再让真实的控制面和第二副本查询原键。只有同时核验调用 ID、状态、占用和页面计数，才完成 F05。

### 6.2.2　每次只换一个断点

- [ ] 在执行器测试替身中放两个 `tokio::sync::oneshot`，分别通知“已点击”和“允许送出回执”。用 `timeout` 等确定事件，避免 `sleep`。每一行都从计数为 0 的页面开始。A 与 B 是两个独立数据面副本。

| 断点 | 操作 | 预期 |
| --- | --- | --- |
| 预留后，accepted 丢失 | 在 B 用同一组织、主体及沙箱按 K 查询 | 找到同一 C。尚未获得许可时可条件终止 |
| 已提交 Pending，许可响应丢失 | B 查旧键，原派发方保持停止 | 计数 0，不补发，确认迟到输入被阻止前保持隔离 |
| 点击已执行，Guest 回执也丢失 | 切到 B，查 C | 计数 1，未知且阻止新写 |
| Guest 已存回执，A 退出 | B 重新 Attach 后查 C | 计数 1，原身份匹配时可追认 |
| 控制面完成后丢失终态帧 | 新会话重用 K，换请求编号 | 返回原结果，计数仍为 1 |
| 同键改坐标、换主体或换工具 | 重送 | 异参冲突或权限拒绝，不能获得他人结果 |

- [ ] 分别模拟 socket 断开、数据面进程退出、Guest 服务重启。第一种情况服务仍能收尾，后两种不能假定内存仍在。客户端禁止重放整个发送队列。

## 6.3　主动撤销和服务排空

### 6.3.1　分开测试主动撤销、过期和排空

1. 在 [sessions.rs](../../crates/l40_api/control/plane/src/routes/public/sessions.rs) 找 `revoke_session`。在 [WebSocket](../../crates/l40_api/data/plane/server/src/native/websocket.rs) 找 `revocation_cache`，确保 UI 桥接返回前 guard 仍在。
2. 创建连接并完成一次观察，再从管理端撤销会话。等待服务端确认失效，发第二次观察。断言被拒或连接已关闭，观察计数保持 1。
3. 新建会话，使用测试时钟推进到会话过期，确保没有输入的空闲 socket 也会停止。单独测试 attach token 到期后重新连接的处理。
4. 在 [排空测试](../../crates/l40_api/data/plane/server/src/drain/tests.rs) 复用关停夹具。分开测升级前、升级后尚未验证、已经连接三种状态。只在测试夹具触发，不停止共享服务。

```sh
cargo test --locked -p pplx-space-data-plane-server --lib drain::tests
cargo test --locked -p pplx-space-data-plane-session-store --lib org_revocation_epoch_starts_at_one_and_advances
```

### 6.3.2　核对写入竞争

- [ ] 在控制面用现有 `DELETE /v1/sessions/{session_id}` 撤销已连接的 UI Session。验证两个副本都停止新操作，截断在途图片，拒绝旧令牌重连。再测组织收权和会话过期。不要把 attach token 的连接期限当成整条会话的寿命。
- [ ] 让撤销与写入竞争。已经获许可的操作仍由内部服务核对。没有权限的客户端不再收到结果。使用另一条重新授权的会话按主体与 K 查询，验证终态保留。
- [ ] 按 [现有排空契约](../../docs/architecture.md) 测试新连接被拒、仍在认证的连接和达到排空时限的连接按既有语义关闭。收到 WebSocket 1012 后重新认证。UI 不传 `after_seq`，不使用 SSE 的 `Last-Event-ID`，只按调用标识恢复。

## 6.4　挂起与恢复

### 6.4.1　用一张表保存恢复前后的身份

1. 用模板摘要固定版本，执行 observe。记录测试内的代次 G、帧 F 和已完成动作键 K。只在测试进程中保存令牌。
2. 在独立测试中让一个动作停在 Pending，调用挂起。预期等待静止或拒绝，不能生成包含在途动作的可复用快照。确认收尾再重新挂起。
3. 恢复后重新授权，依次执行下面四个请求。不要同时变更请求键与其他条件来判断去重。

| 顺序 | 输入 | 预期 |
| --- | --- | --- |
| 1 | 原键 K 查询 | 找到原调用，无新增点击 |
| 2 | 新键，旧 G 与旧帧 F | 拒绝，后端进入次数不变 |
| 3 | 新观察 | 新代次大于 G，图像可解码 |
| 4 | 另一个新键及新帧 | 新动作可以执行一次 |

### 6.4.2　检查所有生命周期入口

- [ ] 在 [集群会话解析](../../crates/l40_api/internal/api/server/src/data_plane_sessions/session_route.rs) 的测试里传入暂停、停止或挂起的目标。验证创建和连接均不会触发 wake。手动通过原生命周期接口恢复。
- [ ] 逐个排查显式挂起、空闲自动挂起、快照入口。冻结桌面和 `begin_dispatch` 必须互斥。未能证明执行静止时禁止制作可重新使用的快照。

```sh
rg -n 'prepare_suspend|notify_resume|PrepareSuspend' crates/l40_api
rg -n 'idle_suspend|suspend_sandbox|create_snapshot' crates/l40_api/control/plane/src
```

- [ ] 读 [Host 的 prepare_suspend 和 notify_resume](../../crates/l40_api/spaced/host/server/src/meta.rs)。持久恢复后推进控制面桌面代次，重新协商能力并同步策略。关闭旧连接。创建绑定新代次的 UI 会话，先查询旧调用，再用新键提交旧帧，必须拒绝。重新观察后用新帧提交才允许操作。
- [ ] 单独测驻留内存的 `pause/resume`。不要改 ECW 的 `pause → suspend` 和 `resume → restore` 映射。快照中回滚的 boot 或动作表不能作为执行成功的唯一证据。

## 6.5　混合版本和回滚

### 6.5.1　先做本地数据库演练

1. 只在独立 PG 测试库准备旧会话样本。记录旧版列表数量和分页结果。
2. 安装能识别新 kind 的候选读端，在关闭新建的情况下升级 schema。重复旧请求，确认没有差异。
3. 创建一条 UI 记录。用计划的回滚版本查询混合列表、详情、撤销状态和历史回执。任一环节无法解析就记为不能直接回滚。
4. 模拟禁止新建和新派发，用兼容恢复服务处理未决状态。不得清空真实表。保存版本、开关与预期差异。

### 6.5.2　按下列顺序完成版本矩阵

- [ ] 开关默认关闭。先发读端和存储校验，验证旧版本返回已有五种会话、能处理既有命令和文件操作。未确认目标读端能解析新 ID、kind、scope 之前，别创建第一条 UI 记录。
- [ ] 部署迁移，加入一条 UI 测试会话。回滚候选版本读取混合列表、分页、读取详情、撤销和核对回执。不能读则保留兼容版本。旧行仍在时严禁强制恢复旧 CHECK。
- [ ] 组合旧 Host 加新 Guest、新 Host 加旧模板或休眠快照、普通 Linux 模板。已有功能可用，新能力明确拒绝。旧数据面不能被分配到需要新 kind 的流量。
- [ ] 在受控环境启用观察，验证后再启用输入。重做“Guest 已存回执”一行，先停新写再查结果。验证旧会话不能继续写，恢复通道仍可用，不清空调用表。

## 6.6　把证据留下来

### 6.6.1　从已有 Python 场景开始

1. 打开 [桌面恢复场景](../../space_smoke/scenarios/native_agent_sandbox_desktop_restore.py)，找到 `@smoke.scenario` 和 `CommandSandboxFixture`。再读 [已有 WebSocket 场景](../../space_smoke/scenarios/native_contract_access_wakes_idle_suspended_sandboxes.py) 中 `_websocket_url` 与 `connect` 的用法。只复用地址校验和连接方式，UI 不自动唤醒。
2. 在类型化 Native 客户端中加入创建、连接、观察、提交、查回执和取消方法。在 fixture 暴露具名操作。用已有超时预算，断言来自 API 和页面，不从日志推断动作。
3. 在 `space_smoke/scenarios/` 新建对应模块。先实现 `native.agent_ui_observe`，确认能找到该场景，再接另外两个。同步 [Bazel 清单](../../space_smoke/BUILD.bazel) 和场景注册。需要故障钩子的场景声明专用依赖，缺少依赖时标为未验证。
4. 先查看 runner 参数。以下第二条命令仅在场景已实现、配置好授权测试环境且选定不可变模板后运行。其他两个场景逐个替换名称。

```sh
uv run --frozen -m space_smoke run --help
SPACE_SMOKE_API_SURFACE=native E2B_TEMPLATE="agent-sandbox@${AGENT_SANDBOX_CONTENT_HASH:?set template hash}" \
  uv run --frozen -m space_smoke run native.agent_ui_observe
```

### 6.6.2　填验收表

- [ ] 新的部署测试按 [space_smoke 规则](../../space_smoke/AGENTS.md) 增加类型化 Python 客户端和场景。参考 [现有桌面恢复场景](../../space_smoke/scenarios/native_agent_sandbox_desktop_restore.py)。新增 `native.agent_ui_observe`、`native.agent_ui_call_recovery`、`native.agent_ui_restore_fence`，分别覆盖连接复用、故障核对与恢复。原恢复场景单独通过无法证明新协议可用。
- [ ] 逐项核对总览 F01–F19。用 API、WebSocket 响应和页面计数判断结果。日志只辅助定位。分开记录创建、Attach、热连接、断线后首操作和峰值内存。清理测试所拥有的资源，不记录令牌、截图或真实页面内容。

| 编号 | 环境 / 版本 | 操作与预期 | 实测 | 剩余问题 |
| --- | --- | --- | --- | --- |
| F05 | 两个数据面副本 | 丢回执后只点击一次 | 待验证 | 待填 |
| F17 | 撤销与排空 | 旧连接不能新写，内部能核对 | 待验证 | 待填 |
| F19 | 新旧版本与 PG | 会话可列出和撤销，回滚无误 | 待验证 | 待填 |
