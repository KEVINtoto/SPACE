合并顺序是：**先把 computer 引擎收口，再迁 browser 的 CDP，然后接出口代理，最后才合成一个服务状态和私有 UDS。** 现在不要同时搬两棵目录树，也不要先改模板或删旧工作区。

## 当前基线

新库 `crates/l40_api/spaced/guest/agent` 已经有：

- `actions.rs` 与回执测试
- `computer/frame.rs` 与 0.2 PNG 测试
- `computer/{backend,capture,x11}.rs` 文件在，但 `computer.rs` 只挂了 `backend` 和 `frame`
- `capture.rs`、`x11.rs` 仍引用旧的 `agent_sandbox_protocol`
- 还没有 `browser/` 模块
- 还没有 `crates/l50_app/spaced/guest/agent/svc`
- `server.rs` 目前是静态图 ObserveUi 草稿，还没接到真实引擎

领域类型已经在 `spaced/guest/ui/model`：`ComputerAction`、`BrowserAction` 都在。

## 模块边界

```text
space-agent 服务库
├── actions          统一回执表、boot_id 去重、取消
├── computer         X11/XTest、截图、帧围栏、PNG
├── browser          CDP、默认隔离上下文
├── egress_proxy     :893 出口策略
└── server           私有 UDS、SO_PEERCRED、桌面锁、RPC 适配

应用入口 svc         只启动和关闭，不放引擎逻辑
spaced guest server  只转发，不引入 X11/CDP
```

规则：纯类型进 model；I/O 留在对应引擎模块；跨引擎状态只放 `server` 的单一服务状态。Computer 和 Browser 互不直接调用，只通过桌面锁和策略版本协作。

## 分步计划

每一步只做一件事。失败就停在本步。旧 `agent-execution/` 先留着对照。

### 第 0 步　先让已有测试继续绿

1. 跑 `cargo test --locked -p pplx-space-spaced-guest-agent --lib actions::tests`
2. 跑 `cargo test --locked -p pplx-space-spaced-guest-agent --lib computer::frame`
3. 确认 `actions` 已用类型化 `Outcome`，不再缓存 HTTP body

验收：回执查询不取消、不预留；PNG 限额测试通过。

### 第 1 步　先收口 computer，不要先搬 browser

原因：2.1.1 的真实抓图依赖 computer；computer 比 CDP 更早形成可测闭环；browser 还依赖出口策略，后接更稳。

1. 把 `computer.rs` 补上 `mod capture;`、`mod x11;`
2. 把 `capture.rs`、`x11.rs` 的 `agent_sandbox_protocol` 改成 `pplx_space_spaced_guest_ui_model`
3. 旧 HTTP `server.rs`、`guest.token`、Base64 适配器不迁
4. 把旧 computerd 里仍有价值的 x11/capture 测试迁到新模块旁
5. 每改一个文件就编译一次：`cargo test --locked -p pplx-space-spaced-guest-agent --lib computer`

验收：computer 模块不再出现 `agent_sandbox_protocol`、`axum`、`guest.token`；无真实 X11 的帧测试通过。真实 Xvfb 测试可以标成 ignored，等 Docker 夹具再跑。

### 第 2 步　把 2.1.1 从静态图换成真实 computer 抓图

1. `ObserveUi` 的 Computer 源改为调用 `computer` 抓一帧并 `encode_png`
2. 继续走现有分块：先 header，再 64 KiB chunk，队列最多 2
3. 拿到 PNG 后立刻放桌面锁
4. 测试仍可用合成帧注入；另加一条真实 backend 的 ignored 测试

验收：临时 UDS 上能拿到与 `encode_png` 一致的 PNG；中途断开后下一次观察成功。

### 第 3 步　再迁 browser CDP

1. 新建 `src/browser.rs`，按旧树搬 `cdp/{transport,session,input,origins,storage,download}` 和 `backend.rs`
2. `locator.js` 一并迁入
3. 导入改到新 model；去掉 Axum `:891` 和 `guest.token`
4. 先编过 CDP 单测，再接 Chromium ignored 测试

验收：`browser` 模块独立编译；默认隔离上下文的创建/失效路径有测试；此时还不接写动作 RPC。

### 第 4 步　最后迁出口代理

1. 搬 `egress_proxy.rs` 与策略测试
2. 策略模型改成 `pplx_space_net_common::NetworkPolicy`
3. 启动时绑定 `127.0.0.1:893`，初始 default-deny
4. 策略未同步前，Computer 和 Browser 写动作都拒绝

验收：代理策略单测通过；`:893` 仍只给 Chromium 出网。

### 第 5 步　合成单一服务状态

在 `server` 里只构造一次：

- 一个 `boot_id`
- 一张 `Actions` 表
- 一把 `tokio::sync::Mutex` 桌面锁
- computer 引擎、browser 引擎、egress 策略状态

禁止每条连接重建。查询和取消走轻量锁，不堵在耗时动作后面。

验收：重复连接不更换 `boot_id`；并发 Computer/Browser 请求不能交错进入后端。

### 第 6 步　补应用入口和私有 UDS

1. 建 `crates/l50_app/spaced/guest/agent/svc`，二进制名 `space-agent`
2. `main` 只做参数、初始化标记、日志、启动和关闭
3. 正式监听 `/run/agentui/agent-ui.sock`，`SO_PEERCRED` 只放行约定 UID
4. 单测继续注入当前 UID

验收：`user` / `agentbrowser` 连私有 socket 失败；root 代理可连。

### 第 7 步　spaced 只做转发

1. Guest Unix 侧增加轻量 `agent_ui` 转发，校验对端是 `agentui`
2. Host 侧仿照 filesystem 转发，保留连接授权
3. `WaitReady` 仅在模板标记和 `space-agent` 就绪时声明 Observe/Action

验收：普通 Linux 镜像仍无 UI；合格模板能经 vsock 读到一帧。

### 第 8 步　模板、夹具，最后才清理旧目录

1. 模板改为只打包 `space-agent`
2. 健康检查改为 UDS，不再 `curl :891/:892`
3. nftables 去掉 891/892，保留 9222 和 893
4. Docker 夹具改为私有 UDS
5. 旧测试、发布引用、回滚镜像都核对完，再删 `agent-execution` 里的双守护进程

验收：`cargo test --locked -p pplx-space-spaced-guest-agent` 与 `cargo arch` 通过；新构建不再依赖旧 HTTP 引擎。

## 测试迁移顺序

1. `actions` 回执测试
2. `computer/frame` PNG 与帧围栏测试
3. `computer` capture/x11 单测
4. 2.1.1 临时 UDS 抓图测试
5. `browser/cdp` 单测
6. `egress_proxy` 策略测试
7. 单进程桌面锁与策略拒绝测试
8. Docker 真实 Xvfb + Chromium
9. 授权 Firecracker VM

不要把后面的实机项提前当成前面模块已经完成的证据。