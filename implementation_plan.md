# 基于 SPACE 实现面向 Agent Code / Browser / Computer 的全栈 Rust 沙箱系统 — 实施方案

## 目标与背景

本方案以 Perplexity **SPACE**（当前仓库基线 `main@527e17d4`）作为底层 MicroVM Execution Fabric，在不侵入 SPACE 核心 `crates/` 的前提下，于独立顶层目录 `agent-execution/` 实现一套面向 AI Agent 的统一工具执行系统，提供 **`run_code`**、**`run_browser`**、**`run_computer`** 三类工具，覆盖控制面/数据面分离、Workspace/Session 生命周期管理、统一 Artifact 抽象、策略与配额治理、审计追踪以及 MCP + HTTP 双协议暴露。

相比原始研究报告（基于公开搜索与旧基线 `13c4c62`），结合本地仓库真实源码核实后，本方案直接复用以下 SPACE 现成原生能力：

| SPACE 原生能力 | 本地源码依据 | 本方案复用方式 |
|---|---|---|
| Native `/v1` 沙箱/命令/SSE/进程控制 | [routes.rs](./crates/l20_domain/public/api/src/routes.rs), [first_sandbox.py](./examples/first_sandbox.py) | `run_code` 直接映射 `createCommand` + SSE（支持 `Accept: text/event-stream` 与 `Last-Event-ID`）+ `:signal`/`:kill` |
| Native `files:*` 读写与目录操作 | [files.rs](./crates/l40_api/api/src/routes/public/files.rs) | 统一 Artifact 上传/提取与代码文件读写，无需自建文件传输层 |
| Port Session + Data Plane 透明代理 | [sessions.rs](./crates/l40_api/api/src/routes/public/sessions.rs#L607-L669), [proxy.rs](./crates/l40_api/data/plane/server/src/native/proxy.rs) | 作为 Gateway ↔ `browserd`/`computerd` 的**主通道**（低延迟 HTTP/WS + session-scoped token）；保留 `createCommand` Command Bridge 作为降级通道 |
| Native Template Runtime (`schema_version = 2`) | [native-template-runtime.md](./docs/native-template-runtime.md), [agent-browser.toml](./templates/firecracker/recipes/agent-browser.toml) | 开机 systemd 托管 `Xvfb`、`openbox`、headed Chromium、`browserd`、`computerd`，原生支持 readiness 探针、cgroup 隔离与 base-snapshot 预热 |
| `NetworkPolicyV1` 出口策略 | [crates/l20_domain/net/common/src/lib.rs](./crates/l20_domain/net/common/src/lib.rs#L330-L350) | Gateway 策略引擎直接编译下发 SPACE 原生 `NetworkPolicyV1`（`default_action: deny` + `allow`/`deny` 白黑名单） |

---

## 全栈纯 Rust 实现可行性深度评估

针对“**全部组件用 Rust 实现的可行度**”，按组件拆解评估如下：

### 总体结论：**高度可行（推荐采用）**

1. **工具链与仓库完全同构**：SPACE 主仓库锁定 Rust `1.100.0`（[rust-toolchain.toml](./rust-toolchain.toml)），核心生态为 `axum` + `tokio` + `serde` + `schemars` + `sqlx` + `tracing`。将 `agent-execution/` 设为**独立 Cargo Workspace**（自带 `[workspace]`），既共享同一 Rust 工具链，又完全不受根 [ARCHITECTURE.toml](./ARCHITECTURE.toml) 和 `cargo arch` 约束（[archcheck README](./crates/tools/archcheck/README.md#L19-L24) 仅扫描根 workspace 成员）。
2. **Guest 镜像极轻量且零运行时依赖**：`agent-browserd`、`agent-computerd`、`agent-guest-ctl` 均编译为原生 Linux 二进制（内存占用 ~10–25 MiB，冷启动 <15 ms），显著优于在 MicroVM 内维护 Python venv + Node 运行时，也更利于 base snapshot 体积控制与 `space-sessions.slice` 内存限制。
3. **单一强类型协议 Crate（Zero Schema Drift）**：Gateway、SPACE Client、MCP Server、Mock SPACE、`browserd`、`computerd` 共享 `agent-sandbox-protocol`，通过 `schemars` 自动导出 LLM / MCP JSON Schema，杜绝跨语言字段漂移。

### 逐组件可行性与选型对比

| 模块 | 纯 Rust 可行度 | 核心 Crate | 关键优势与注意点 |
|---|---|---|---|
| **Tool Gateway + SPACE Client + Workspace/Artifact/Policy + MCP** | **10 / 10** | `axum`, `tokio`, `reqwest`, `sqlx` (SQLite/PG), `schemars`, `rmcp` (官方 Rust MCP SDK), `tracing`, `sha2` | 完美契合高并发 SSE 流解析、`CancellationToken` 级联取消、`rmcp` 原生支持 Streamable HTTP 与 stdio。注意不直接 path-depend 根 workspace 的 `workspace = true` crate，而在 `agent-space-client` 中定义严格对齐的 wire 类型并用契约测试锁死。 |
| **Guest `computerd`（截图 + 输入注入 + `frame_id` 围栏）** | **9.5 / 10** | `axum`, `x11rb` (`features = ["xtest"]`), `image` (`png`), `sha2` | **优于 Python + `xdotool`/`scrot`**：纯 Rust 直连 X11 socket 执行 `GetImage` 截屏与 `XTest` 键鼠事件，无子进程派生延迟。唯一需注意两点：(1) `Xvfb` 启动时启用 XTEST 扩展；(2) 非 ASCII/Unicode 文本输入通过 `X11 Selection` 剪贴板写入 + `Ctrl+V`（或动态 keysym 映射）处理。通过 `ComputerBackend` trait 预留 Wayland/PipeWire/uinput 扩展。 |
| **Guest `browserd`（浏览器控制）** | **8 / 10（核心权衡点）** | **自研轻量 Rust CDP Engine**（`tokio-tungstenite` + `serde_json` + 内置 Actionability JS） | 详见下方三条路线对比。 |
| **Mock SPACE + Docker Linux E2E 测试** | **10 / 10** | `axum` + `tokio::process` + Docker Ubuntu 24.04 容器 | 本机 macOS 上可直接 `cargo test` 跑完所有协议/契约测试，并由 Docker 容器运行真实 Linux `Xvfb` + `openbox` + `Chromium` + `agent-browserd` + `agent-computerd` 完成三工具端到端闭环验证。 |

### `browserd` 全 Rust 三条技术路线对比

| 路线 | 是否真正纯 Rust | 核心原理 | 优点 | 风险 / 局限 |
|---|---|---|---|---|
| **B1. 纯 Rust 轻量自研 CDP Engine（本方案推荐）** | **是（100%）** | 基于 `tokio-tungstenite` 封装 CDP 稳定域（`Target`/`Page`/`Runtime`/`DOM`/`Accessibility`/`Input`/`Network`/`Browser`/`Emulation`）+ 注入轻量 Actionability/Locator JS | 零 Node 依赖；对 Chromium 升级前向兼容（避免自动生成全量 CDP 类型反序列化崩溃）；原生支持 `Target.createBrowserContext` 真隔离、`Accessibility.getFullAXTree`（极适合 Agent）、`Browser.setDownloadBehavior`、cookies/`storageState`、以及 suspend/wake 后 CDP WS 自动重连；与 `computerd` 共享同一 headed Chromium 窗口。 | 仅支持 Chromium（SPACE 本身即单 Chromium 栈）；极复杂的跨源 iframe/Shadow DOM 嵌套定位需按需迭代补强。 |
| **B2. 纯 Rust `chromiumoxide`** | 是（100%） | 使用社区 `chromiumoxide` crate 驱动 CDP | 初期少写少量 WS 胶水代码。 | 上游维护节奏较慢；庞大的代码生成 CDP 结构体在新版 Chromium 上易出现未知字段/枚举反序列化问题；suspend 后断线重连和细粒度下载/对话框控制定制不便。 |
| **B3. `playwright-rs` 绑定** | **否（伪纯 Rust）** | Rust 通过 stdio JSON-RPC 驱动 Node.js Playwright Driver 子进程 | 复用 Playwright 全量 locator 引擎。 | 底层仍需打包和运行 Node.js driver，且非官方绑定版本与 SPACE [agent-browser.toml](./templates/firecracker/recipes/agent-browser.toml) 锁定的 Playwright `1.65.1` 容易错配——若接受 Node.js，反不如直接用 TS + 官方 Playwright。 |

---

## User Review Required

> [!IMPORTANT]
> **请重点确认 `browserd` 的实现路线（默认按路线 B1：100% 纯 Rust 实现）：**
> - 本方案默认采用 **全栈 100% 纯 Rust**（包括 `browserd` 采用 **路线 B1：纯 Rust 轻量 CDP Engine + 内置 Actionability/Locator + `BrowserBackend` trait**），以实现零 Node 运行时依赖、单二进制部署、共享协议 crate 及 suspend/wake 断线自愈。
> - `browserd` 的对外 HTTP API 与 `BrowserBackend` trait 完全解耦：若你在真实复杂网页中更看重 Microsoft Playwright 完整引擎（如复杂跨源 Shadow DOM/frame 链），随时可将该组件替换为“TS/Playwright（复用 SPACE `agent-browser.toml` 锁定的 Playwright 1.65.1）”而**不影响 Gateway、协议 Schema、`run_code`、`run_computer` 及任何测试契约**。
> - 请在批准前确认：**按全栈 100% 纯 Rust（路线 B1）推进**，还是将 **`browserd` 改为 TS/Playwright 混合栈**？

> [!WARNING]
> **关于 guest 端口安全边界、冷启动防抢跑、监听端归属、受控出口代理与三 UID 权限隔离的源码核实结论：**
> 1. 从 [firewall.rs](./crates/l40_api/node/mgr/server/src/firewall.rs#L1509-L1535) 确认，SPACE `port-sessions` 通过 nftables DNAT 转发到 guest 网卡地址（`{vpeer_ip}:{guest_port}`），而非 `127.0.0.1`。因此 **Chromium CDP 必须锁死在 `127.0.0.1:9222`**，绝不对外开启 port-session。
> 2. 从 [agent-browser.toml](./templates/firecracker/recipes/agent-browser.toml#L90-L121) 与 [code-runtime.toml](./templates/firecracker/recipes/code-runtime.toml#L201-L212) 确认，父模板授予 `user` 免密 sudo 且 `/usr/local/bin/space-chromium` 指向 `user` 可写的缓存。因此 `agent-sandbox.toml` 必须：(a) 撤销 `user` 免密 sudo；(b) 将完整 Chromium 发行目录安装至 **`root:root 0755` 的 `/opt/space-chromium`**；(c) 采用 **三 UID 隔离**：`user`（`run_code`）、`agentbrowser`（`xvfb`/`openbox`/headed `Chromium`）、`agentui`（`browserd`+受控出口代理、`computerd`、`agent-guest-ctl`）；(d) **监听端归属保护**：`agent-browserd`（控制 `:891`、出口代理 `:893`）与 `agent-computerd`（`:892`）使用特权端口（`< 1024`），二进制设为 `0750 root:agentui` + `cap_net_bind_service=+ep`，从内核层杜绝 `user`/`agentbrowser` 在冷启动或重启窗口抢占端口截获令牌；同时 `browserd` 连接 `127.0.0.1:9222` 前校验 `/proc/net/tcp` 监听端 UID 必须为 `agentbrowser`。
> 3. 从 [rootfs-builder.sh](./templates/firecracker/seed/rootfs-builder.sh#L628-L686)、[render.rs](./crates/l40_api/build/mgr/engine/src/runtime/render.rs#L61-L119) 与 [check.sh](./crates/l40_api/build/mgr/engine/src/runtime/check.sh#L22-L34) 确认：`space.target` 依赖 `spaced.service`，`SetRuntime` 生成的 5 个应用在 `space.target` 后并发启动、固定 `OOMScoreAdjust=0` 且禁止对其添加 drop-in（但允许 `spaced.service.d` 与 `space-workloads.service.d`）。因此：
>    - 将 `agent-sandbox-init.service` 通过 `/etc/systemd/system/spaced.service.d/10-agent-init.conf` 设为 **`spaced.service` 的强制有序前置**（`Requires=` + `After=`），并接入 `space.target.requires/`，确保初始化或防火墙失败时 **`spaced`（即 `run_code`）与 5 个桌面 app 全部被同一扇门锁死**；同时 5 个应用经启动守卫在 `/run/agent-init/ready` 缺失时拒绝启动；
>    - `run_code` 资源隔离采用 `/etc/systemd/system/space-workloads.service.d/10-agent-limits.conf` 设置聚合 `MemoryMax`/`TasksMax`/`CPUWeight`（加进程侧 `prlimit` 与自调 `oom_score_adj=500` 辅助软约束），完全保留 SPACE 原生 `:signal`/`:kill` 控制且不依赖不可行的 `user` root-cgroup 迁移。
> 4. Chromium 的 CDP `Fetch` 存在不拦截的 CORS 预检路径且无法阻止 DNS rebinding，因此强制出口边界由 **`agentui` 内置受控代理（`127.0.0.1:893`，单次 DNS 解析后校验 IP 并直接连接固定 IP，策略热更新时立即关闭违规已有隧道）+ Chromium `--proxy-server` / `--proxy-bypass-list=<-loopback>` + Chromium 托管策略 `URLBlocklist` 封死本地 scheme + `nftables` 禁止 `agentbrowser` 绕过代理直连** 共同落实。

> [!NOTE]
> **首版务实架构边界（明确契约、避免过度设计）：**
> - **租户与实例边界**：首版按**可信单租户、单 Gateway 实例**部署（SQLite + 进程内并发锁，HTTP 与 MCP `/mcp` 共用 Gateway Bearer，非 loopback 经反代终止 TLS，`/mcp` 强制校验 `Origin` 头，`--mcp-stdio` 限定本地可信边界）；代码预留 `TenantContext` 与存储 trait 以便后续扩展多租户/多实例 HA。
> - **隐私存储边界**：Gateway SQLite 与审计日志严格遵守脱敏白名单；`run_code` 源代码默认改经 `files:write` 暂存脚本文件执行（执行后即删），既避免源码进入 SPACE `data_plane_sessions.adapter_state`（[sessions.rs:519](./crates/l40_api/api/src/routes/public/sessions.rs#L519)），又绕开 256 KiB argv 上限；若调用方显式传入 `run_code.env` 会按 SPACE 原生契约随命令记录（敏感密钥指引使用 SPACE `credential_references`），VM suspend 快照与显式 Artifact 按各自保留策略留存。
> - **验收环境**：本次在当前 macOS 环境完整交付 **Tier 1 单元/状态机/契约测试 + Tier 2 Docker 真实 Linux 三 UID/Chromium/X11/防火墙端到端测试 + `cargo arch` 检查**；Tier 3 Firecracker/KVM 实测（systemd/cgroup、冷启动、suspend/restore）归属已授权的 Linux x86_64 + KVM 环境并使用仓库 typed `space_smoke` 场景。

---

## 系统架构设计

### 总体拓扑（控制面 / 数据面分离）

```mermaid
flowchart LR
    Agent["Agent / LLM Client (HTTP or MCP)"]
    GW["agent-tool-gateway (Axum + rmcp)"]
    DB[("Gateway State DB (SQLite / PG)")]
    ART[("Artifact Store (Content-Addressed)")]
    API["SPACE Management API (/v1)"]
    DP["SPACE Data Plane (/v1/sessions)"]
    VM["Firecracker microVM (agent-sandbox)"]
    SPACED["spaced (SPACE Guest Agent)"]
    DISP["Xvfb :99 + openbox"]
    CH["Headed Chromium (127.0.0.1:9222)"]
    BD["agent-browserd (:891 / proxy :893)"]
    CD["agent-computerd (:892)"]
    CTL["agent-guest-ctl (CLI Fallback)"]

    Agent -->|"HTTP /v1/tools/call or MCP /mcp"| GW
    GW --> DB
    GW --> ART
    GW -->|"Bearer SPACE_API_TOKEN"| API
    GW -->|"SSE /events (run_code & fallback)"| DP
    GW -->|"Port Proxy /proxy/* (primary)"| DP
    API -.->|"Reconcile VM & Lifecycle"| VM
    DP <-->|"Command & Files"| SPACED
    DP -->|"Private Port DNAT"| BD
    DP -->|"Private Port DNAT"| CD
    SPACED -.->|"Command Bridge Fallback"| CTL
    CTL -->|"127.0.0.1"| BD
    CTL -->|"127.0.0.1"| CD
    BD -->|"CDP WS 127.0.0.1:9222"| CH
    CH --> DISP
    CD -->|"X11 GetImage + XTest"| DISP
```

### 核心调用时序

#### 1. `run_code`（复用 SPACE 原生 Command + SSE + Process Control）

```mermaid
sequenceDiagram
    participant Agent
    participant GW as agent-tool-gateway
    participant API as SPACE API
    participant DP as SPACE Data Plane
    participant Guest as spaced / Guest Process

    Agent->>GW: POST /v1/tools/call (run_code, call_id)
    GW->>GW: Policy/Quota check + Ensure Workspace (wake if paused/suspended)
    GW->>API: POST /v1/sandboxes/{id}/commands (Idempotency-Key=call_id)
    API-->>GW: 201 {session_id, process_id, attach.events_url, attach.token}
    GW->>GW: Validate attach origin/path (no redirects, no proxy)
    GW->>DP: GET /v1/sessions/{sid}/events (Bearer attach.token, SSE)
    DP->>Guest: Start interpreter (python3 -c / bash -lc / node -e)
    loop Streaming with max_stdout_bytes & Gateway deadline
        Guest-->>DP: stdout / stderr (base64)
        DP-->>GW: SSE event frames (track Last-Event-ID)
    end
    alt Normal completion
        Guest-->>DP: process_exited (exit_code, status)
        DP-->>GW: process_exited frame
        GW-->>Agent: ToolResult(status=succeeded/failed, exit_code, stdout, stderr)
    else Agent cancel or Gateway deadline exceeded
        GW->>API: POST /v1/sandboxes/{id}/processes/{pid}:signal (SIGTERM=15)
        Note over GW: Wait grace period (default 3s)
        GW->>API: POST /v1/sandboxes/{id}/processes/{pid}:kill (SIGKILL)
        GW-->>Agent: ToolResult(status=cancelled/timed_out)
    end
```

#### 2. `run_browser` 与 `run_computer` 共享同一 Headed Chromium + `frame_id` 围栏

```mermaid
sequenceDiagram
    participant Agent
    participant GW as agent-tool-gateway
    participant DP as SPACE Data Plane Proxy
    participant BD as agent-browserd
    participant CD as agent-computerd
    participant X as Xvfb :99 + Chromium

    Agent->>GW: run_browser(action=navigate, url="https://...")
    GW->>GW: URL/SSRF Policy Check + Ensure Port Session (:891)
    GW->>DP: POST /v1/sessions/{port_sid}/proxy/v1/browser/action
    DP->>BD: POST /v1/browser/action
    BD->>X: CDP Target/Page/Input/Accessibility
    X-->>BD: PageState + AX snapshot / PNG bytes
    BD-->>GW: Response (+ optional download path / image bytes)
    GW->>GW: Persist PNG/download -> Artifact Store (art_*)
    GW-->>Agent: ToolResult(result=PageState, artifacts=[art_*])

    Agent->>GW: run_computer(action=observe)
    GW->>DP: POST /v1/sessions/{port_sid_2}/proxy/v1/computer/action
    DP->>CD: POST /v1/computer/action (observe)
    CD->>X: X11 GetImage -> PNG + 160x100 thumbnail + active window
    CD-->>GW: frame_id=42 + PNG bytes
    GW-->>Agent: ToolResult(frame_id=42, artifacts=[art_screenshot])

    Agent->>GW: run_computer(action=click(x,y), expected_frame_id=42, fence=smart)
    GW->>GW: Acquire per-workspace ui_mutex (serialize Browser/Computer UI writes)
    GW->>CD: click(x, y, expected_frame_id=42, capture=post_action_settled)
    CD->>CD: Check active window + 96x96 ROI diff + global macro-diff
    alt Within fence threshold (ignores unrelated GIF/cursor)
        CD->>X: XTest MotionNotify + ButtonPress + ButtonRelease
        CD->>X: Poll frames until settled (or settle_timeout_ms)
        CD-->>GW: ok + frame_id=43 + settled PNG (or keyframes)
    else Window/ROI/Layout changed
        CD-->>GW: 409 STALE_FRAME (current_frame_id=43, reason, retryable=true)
    end
```

### 同 Sandbox 下三工具协同与防干扰架构

默认采用 **`WorkspaceTopology::Unified`（1 Workspace = 1 SPACE Sandbox）**，让 `run_code`、`run_browser`、`run_computer` 共享 `/home/user/workspace` 与同一个 headed Chromium 进程；同时也支持高安全场景配置为 **`WorkspaceTopology::IsolatedByTool`**（将 `run_code` 与 `browser/computer` 拆分到两个独立 Sandbox，通过 Artifact Store 中转文件）。

在默认单 Sandbox 共享模式下，针对 6 类跨工具干扰面设立明确防线：

| 干扰维度 | 潜在冲突 | 工程防线 |
|---|---|---|
| **1. UI 输入/焦点竞态** | `run_browser` 与 `run_computer` 并发抢鼠标、焦点或剪贴板 | Gateway 维护按 `workspace_id` 粒度的 **`ui_mutex`**，串行化同一沙箱内 `run_browser`/`run_computer` 的所有 UI 写操作（支持排队等待或 `busy_policy: reject`），**且取消/超时时须等 guest 确认动作终止并释放 `held_keys`（或超时标记会话待恢复）后才释放锁**；`run_code` 不受 `ui_mutex` 阻塞，可并行运行。 |
| **2. CPU / 内存 OOM 争抢** | `run_code` 死循环或内存泄漏触发 OOM Killer 杀掉 Chromium/Xvfb | [render.rs](./crates/l40_api/build/mgr/engine/src/runtime/render.rs#L105-L108) 固定 `SetRuntime` 为 `OOMScoreAdjust=0` 且 [process.rs:2500](./crates/l40_api/spaced/guest/execution/src/process.rs#L2500) 在降权前把命令放进 `space-workloads.service`（普通 `user` 无权自建 root cgroup scope）。因此在模板中通过 **`/etc/systemd/system/space-workloads.service.d/10-agent-limits.conf`** 配置 `run_code` 聚合限额（`MemoryMax=50%`, `TasksMax=512`, `CPUWeight=50`），保留 SPACE 原生 `:signal`/`:kill` 完整控制；并辅以进程侧 `prlimit` 与自调 `/proc/self/oom_score_adj=500` 软约束（在 Docker 环境亦可独立验证）。 |
| **3. 进程误杀、可执行文件篡改、监听抢占与越权访问** | `run_code` 提权、篡改 `user` 可写缓存、抢占控制/代理端口截获令牌、直连 `9222`，或被攻破 Chromium 读取 `guest.token` | **撤销免密 sudo + Root 只读 Chromium + 三 UID 隔离 + 特权监听端归属 + nftables**：删除 `/etc/sudoers.d/user`；完整 Chromium 装至 `root:root 0755` `/opt/space-chromium/`；三 UID：`user`（`run_code`）、`agentbrowser`（`xvfb`/`openbox`/`Chromium`）、`agentui`（`browserd`+出口代理/`computerd`/`agent-guest-ctl`）；控制与代理改用特权端口 **`891`/`892`/`893`**（二进制 `0750 root:agentui` + `cap_net_bind_service=+ep`，冷启动或重启窗口内 `user`/`agentbrowser` 均无法 `bind` 抢占）；`browserd` 连接 `127.0.0.1:9222` 前校验 `/proc/net/tcp` 监听 UID == `agentbrowser`；本地 `nftables` 仅允许 `agentui`/`agentbrowser` 访问 `lo:9222`，仅 `agentbrowser` 访问 `lo:893`，仅 `agentui` 访问 `lo:891/892`。 |
| **4. X11 屏幕与剪贴板污染** | `run_code` 修改 `DISPLAY` 或读写 X11 剪贴板干扰桌面 | `run_code` 默认不注入 `DISPLAY`；`Xvfb` 由 `agentbrowser` 以 `-auth /run/agentbrowser/Xauthority`（`0640 agentbrowser:agentui`）运行，Chromium 亦显式设 `XAUTHORITY=/run/agentbrowser/Xauthority`，`user` 无权窥屏或篡改剪贴板。 |
| **5. 磁盘打满与目录污染** | `run_code` 写满 `/tmp` 或破坏 Chromium profile / 下载文件 | 模板为 `/tmp` 挂载有界 `tmpfs`（如 `size=512M`）；共享工作目录在 `/home/user/workspace`（`agentws` 组，受 VM `disk_mib` 总额约束）；Chromium profile 位于 `/var/lib/agentbrowser/browser-profile`（`0700`），浏览器下载暂存于受保护目录 `/var/lib/agentbrowser/downloads/{context_id}/`（`0750 agentbrowser:agentui`，`user` 不可篡改）。 |
| **6. 网络出口策略差异与真实请求绕过** | `run_code` 与 `run_browser` 域名白名单不同；HTTP 重定向、CORS 预检、DNS rebinding、本地 scheme 或 `run_computer` 地址栏输入绕过策略 | **三层强制出口防线**：(1) SPACE `NetworkPolicyV1` 在 VM 边界兜底；(2) **受控出口代理（`agentui` 在 `127.0.0.1:893` 运行 HTTP + `CONNECT` 代理）+ `nftables` 禁止 `agentbrowser` 绕过代理直连外部/私网/回环**，代理用**单次 DNS 解析结果**校验 IP 并直连固定 IP，且策略热更新时在确认前**立即关闭违规已有隧道**；(3) Chromium 强制 `--proxy-server=http://127.0.0.1:893 --proxy-bypass-list=<-loopback>` 并通过托管策略 **`URLBlocklist` 封死 `file://`/`chrome://`/`devtools://`**（即使 CDP 断开仍生效），CDP `Fetch` 仅作页面级友好诊断层。Unified 下受控代理只约束浏览器；若 `run_code` 需要比浏览器更严格的独立出网规则，必须选用 `IsolatedByTool` 拓扑。 |

---

## 目录结构与 Proposed Changes

所有新增业务代码位于独立顶层 Cargo Workspace `agent-execution/`，SPACE 仓库已有区域仅新增 1 个 Firecracker 模板配方文件（不触碰任何 `crates/` 下的现有代码）。

```text
agent-execution/
├── Cargo.toml                              # [NEW] 独立 Cargo workspace (edition 2024, rust-version 1.100.0)
├── README.md                               # [NEW] 架构、快速启动、配置与运维说明
├── crates/
│   ├── protocol/                           # [NEW] agent-sandbox-protocol
│   ├── space-client/                       # [NEW] agent-space-client
│   ├── gateway/                            # [NEW] agent-tool-gateway (lib + bin + export-schemas + publish-template + tests/docker_e2e.rs)
│   ├── browserd/                           # [NEW] agent-browserd (guest pure-Rust CDP daemon + egress proxy)
│   ├── computerd/                          # [NEW] agent-computerd (guest pure-Rust X11 daemon)
│   ├── guest-ctl/                          # [NEW] agent-guest-ctl (Command Bridge fallback CLI)
│   └── mock-space/                         # [NEW] agent-mock-space (SPACE /v1 Control+Data Plane simulator)
├── schemas/                                # [NEW] 自动导出的 JSON Schema 文件
│   ├── run_code.schema.json
│   ├── run_browser.schema.json
│   ├── run_computer.schema.json
│   └── tool_result.schema.json
└── docker/
    └── agent-sandbox-dev/                  # [NEW] 本地 Docker Linux 三 UID 桌面 E2E 验证环境
        ├── Dockerfile
        └── entrypoint.sh

templates/firecracker/recipes/
└── agent-sandbox.toml                      # [NEW] SPACE Firecracker 统一三工具模板配方
```

---

### Component 1: 共享协议层 (`agent-execution/crates/protocol`)

#### [NEW] `agent-execution/Cargo.toml`
#### [NEW] `agent-execution/crates/protocol/Cargo.toml`
#### [NEW] `agent-execution/crates/protocol/src/{lib.rs, envelope.rs, tools.rs, browser.rs, computer.rs, error.rs, workspace.rs, policy.rs}`

定义跨 Gateway、MCP、Guest Daemon 与测试套件共享的强类型模型，全部派生 `Serialize`, `Deserialize`, `schemars::JsonSchema`：

1. **统一返回信封 `ToolCallResponse` 与 `ToolUsage`**（明确区分单次调用实测与沙箱级观测）：
   ```rust
   #[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
   pub struct ToolCallResponse {
       pub call_id: String,               // 客户端传入或 Gateway 生成 tc_01J...
       pub session_id: String,            // ses_01J...
       pub workspace_id: String,          // ws_01J...（按 session_id 事务性唯一绑定）
       pub sandbox_id: Option<String>,    // sbx_...；前置拒绝或创建失败尚无沙箱时为 null
       pub status: ToolCallStatus,        // succeeded | failed | timed_out | cancelled | indeterminate
       pub result: serde_json::Value,
       pub artifacts: Vec<ArtifactRef>,
       pub warnings: Vec<String>,
       #[serde(default)]
       pub redacted_on_replay: bool,      // 敏感负载未落盘，重放时置 true
       pub error: Option<ToolError>,
       pub usage: ToolUsage,              // 拆分为调用实测(wall_ms/bytes) + 可选 sandbox_snapshot 观测值
   }

   #[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
   pub struct ToolError {
       pub code: ToolErrorCode,           // STALE_FRAME | TIMEOUT | CANCELLED | IDEMPOTENCY_CONFLICT | IN_FLIGHT | OUTCOME_UNKNOWN | SESSION_EXPIRED | POLICY_DENIED | QUOTA_EXCEEDED | SANDBOX_UNAVAILABLE | GUEST_ERROR | INVALID_INPUT
       pub message: String,
       pub retryable: bool,
       pub details: serde_json::Value,
   }
   ```
2. **三类工具输入 Schema（统一 `call_id`、`import_artifacts` 与带代际的 `FrameToken`）**：
   - **统一调用标识**：三种输入均提供可选 `call_id: Option<String>`（HTTP 亦可传 `Idempotency-Key` 头，二者同传须一致否则 `400 INVALID_INPUT`；未传时由 Gateway 生成 `tc_{uuidv7}`；MCP `notifications/cancelled` 通过 `RequestId -> call_id` 映射取消同一调用）。
   - `RunCodeInput`: `call_id`, `session_id`, `language` (`python` | `shell` | `node`), `code`（单次上限 ≤ 16 MiB，默认经文件暂存执行，不塞入 256 KiB argv）, `cwd` (default `"/home/user/workspace"`), `env`, `timeout_ms` (default `30_000`, max `120_000`), `files` (预写输入，校验总大小 ≤ 3 MiB 对齐 `files:write_batch` 上限), `import_artifacts: Vec<ArtifactImport>`（从 Artifact Store 导入至 `/home/user/workspace/artifacts/`，以 `user` 写入）, `collect_artifacts` (产出提取受总额度限制)。结果补充 `output_complete: bool` 与 `truncation_reason`。
   - `RunBrowserInput`: `call_id`, `session_id`, `context_id` (可选，默认按 `session_id` 隔离), `page_id` (可选), `import_artifacts: Vec<ArtifactImport>`（写入受保护上传目录供 `agentbrowser` 使用）, `timeout_ms` (default `30_000`, max `120_000`), `action` (`create_context` | `close_context` | `navigate` | `click` | `type` [含 `mode: auto|keystroke|insert_text`, `delay_ms`, `clear_first`, `submit`] | `select` | `press` / `key_combo` [支持标准化修饰键 `Ctrl`/`Alt`/`Shift`/`Meta`/`Mod` 与功能键] | `key_down` | `key_up` | `scroll` | `evaluate` | `screenshot` | `snapshot` (DOM+AX树) | `wait` | `download` | `export_storage_state` | `import_storage_state`).
   - `RunComputerInput`: `call_id`, `session_id`, `expected_frame_id: Option<FrameToken>`（格式 `frm_{boot_epoch}_{seq}`，绑定桌面执行代际）, `frame_fence: FrameFenceMode` (`smart` 默认 | `strict` | `none`), `capture: FrameCaptureOptions` (`post_action_settled` 默认 | `keyframes` | `before_and_after` | `none`), `timeout_ms`, `action` (`observe` | `move` | `click` | `double_click` | `drag` | `type` [含 `mode: auto|keystroke|paste`, `delay_ms`, `paste_shortcut`, `restore_clipboard`] | `key` / `key_combo` [含 `repeat`, `hold_ms`] | `key_down` | `key_up` | `scroll` | `clipboard_read` | `clipboard_write` | `wait`).
3. **三层独立状态模型**（避免压成单一 boolean）：
   - `ToolCallState`: `Admitted`（已落盘、绝对尚未发送） | `Dispatched`（**在首次可能修改 guest/SPACE 状态的请求前原子提交**，包含 `files:write_batch`、`createCommand`、`action`） | `CancelRequested` | `Succeeded` | `Failed` | `TimedOut` | `Cancelled` | `Indeterminate`（`Dispatched` 后断线/重启且结果不明，永不自动重发）
   - `WorkspaceLifecycle`: `Creating` | `Active` | `Draining` | `Paused` | `Suspended` | `Deleting` | `Deleted` | `Failed`
   - `ProcessOutcome`: `Exited(i32)` | `Signaled(i32)` | `TimedOut(Option<i32>)` | `Unknown`

---

### Component 2: SPACE Native `/v1` 客户端 (`agent-execution/crates/space-client`)

#### [NEW] `agent-execution/crates/space-client/Cargo.toml`
#### [NEW] `agent-execution/crates/space-client/src/{lib.rs, config.rs, http.rs, sse.rs, models.rs, network_policy.rs, error.rs}`

严格遵循 [first_sandbox.py](./examples/first_sandbox.py)、[routes.rs](./crates/l20_domain/public/api/src/routes.rs) 与 [docs/api/index.md](./docs/api/index.md) 的安全与协议约定：

- **传输安全守卫**：
  - 禁止自动跟随重定向（`reqwest::redirect::Policy::none()`）与隐式继承环境代理（`no_proxy()`），防止泄露管理/会话 token；
  - 非 loopback (`127.0.0.1`/`localhost`/`::1`) 强制要求 HTTPS；
  - 每次 attach `events_url` 或 `port-session` `proxy` URL 时严格校验 origin 与路径前缀匹配 `data_plane_url`，绝不向未验证的目标发送 `attach.token`；
  - 管理接口只用 `SPACE_API_TOKEN`，Data Plane 只用 session-scoped `attach.token`，永不混用。
- **完整覆盖 SPACE Native `/v1` 契约**：
  - **Sandbox & Operations**: `create_sandbox` (`POST /v1/sandboxes` 202)、`get_operation` (`GET /v1/operations/{op_id}`)、`wait_operation`（处理 `succeeded`/`failed`/`canceled`/`expired`）、`get_sandbox`、`pause`/`:suspend`/`:wake`/`:start`/`:stop`、`delete_sandbox`（内置 `suspend-snapshot upload in flight` 409 重试逻辑，同 [space_smoke/native.py](./space_smoke/native.py#L38-L52)）、`get_stats` (`GET /v1/sandboxes/{id}/stats`)、`update_sandbox` (`PATCH /v1/sandboxes/{id}`).
  - **Commands & SSE Stream**: `create_command`（`POST /v1/sandboxes/{id}/commands` 固定发 `Accept: application/json` 取 201 句柄并携带 `Idempotency-Key`）、`attach_command_events`（单独 `GET /v1/sessions/{sid}/events` 发 `Accept: text/event-stream`，解析 `stdout`/`stderr` base64、`process_exited`、`error`、`resync_required`，支持 `Last-Event-ID` 断线续传；严格要求观测到 `process_exited` 才判成功；断线恢复时若经 `GET /v1/sandboxes/{id}/processes/{pid}` 拿到 `state: exited`，明确标注 `output_complete = false` 与原因 `recovered_exit_only`，并与 `resync_required`、上游截断和 Gateway 主动限额截断严格区分）。
  - **Process Control**: `list_processes`、`get_process`、`signal_process` (`:signal`)、`kill_process` (`:kill`)。
  - **Files**: `stat_file`、`list_files`、`read_file`（流式二进制，≤ 16 MiB）、`write_file`（≤ 16 MiB）、`write_file_batch`（数据+路径 ≤ 3 MiB）、`mkdir`、`remove_file`、`rename_file`。
  - **Port Sessions & Proxy**: `create_port_session`（`POST /v1/sandboxes/{id}/port-sessions`，携带稳定 `Idempotency-Key`，分别跟踪 `session.expires_at` 与 `attach.expires_at`）、`revoke_session`、`proxy_request`（向 `{data_plane_url}/v1/sessions/{sid}/proxy/{subpath}` 转发 HTTP 请求；发写动作前主动按剩余 TTL 提前续期，不在 `Dispatched` 后对写动作盲目重试）。
  - **NetworkPolicyV1**: 严格对应 [crates/l20_domain/net/common/src/lib.rs](./crates/l20_domain/net/common/src/lib.rs#L1397-L1405) 的外部标签序列化格式（`{"ip": ...}` / `{"cidr": ...}` / `{"domain": ...}` / `{"wildcard_domain": ...}`）。

---

### Component 3: Guest Browser 服务 (`agent-execution/crates/browserd`)

#### [NEW] `agent-execution/crates/browserd/Cargo.toml`
#### [NEW] `agent-execution/crates/browserd/src/{lib.rs, main.rs, backend.rs, egress_proxy.rs, cdp/mod.rs, cdp/transport.rs, cdp/session.rs, cdp/locator.js, server.rs}`

纯 Rust 高性能浏览器控制守护进程，以 `agentui` 运行，默认监听特权控制端口 `0.0.0.0:891`（`CommandBridgeOnly` 模式可配置 `--bind 127.0.0.1:891`）并内置**受控出口代理 `127.0.0.1:893`**（二进制权限 `0750 root:agentui` + `cap_net_bind_service=+ep`）：

1. **`BrowserBackend` 异步 Trait**：抽象 `create_context`, `close_context`, `navigate`, `click`, `type_text`, `select`, `press`, `key_down`, `key_up`, `scroll`, `evaluate`, `screenshot`, `snapshot`, `wait`, `list_downloads`, `export_storage_state`, `import_storage_state`, `cancel_action`, `health`，支持单元测试替换 `MockBrowserBackend`。
2. **轻量前向兼容 CDP Transport (`cdp/transport.rs`)**：
   - 连接 `http://127.0.0.1:9222/json/version` 前先读取 `/proc/net/tcp` 校验监听 `127.0.0.1:9222` 的 socket 归属 UID 必须为 `agentbrowser`（防止重启窗口端口劫持），再建立单条多路复用浏览器级 WebSocket；
   - 通过 CDP `sessionId`（`Target.attachToTarget` `flatten: true`）并发复用所有 Page/Context 会话；
   - **Suspend/Wake 与重启恢复**：`browserd` 重启或 WS 断连重连后，通过 `Target.getTargets` 重新发现存活的 `browserContextId`/`targetId` 映射；若因 Chromium 重启导致旧 `context_id`/`page_id` 已不存在，明确返回 `SESSION_EXPIRED` 错误引导重建，绝不静默误操作其他标签页。
3. **BrowserContext 隔离、前台同步与受保护下载 (`cdp/session.rs`)**：
   - 每个 `context_id` 调用 `Target.createBrowserContext({disposeOnDetach: false})` 获得独立 cookie/storage 分区；
   - `Target.createTarget({browserContextId, url: "about:blank"})` 创建独立页签，支持 `Emulation.setDeviceMetricsOverride` 视口设置；**每次操作指定 `page_id` 时调用 `Page.bringToFront`**，保证 CDP 目标页与 X11 屏幕当前可见前台页一致（便于跨 `run_browser` / `run_computer` 交接）；
   - 通过 `Browser.setDownloadBehavior` 将下载定向到受保护目录 `/var/lib/agentbrowser/downloads/{context_id}/`（`0750 agentbrowser:agentui`，`user` 不可篡改）；由于 CDP 下载完成事件中文件路径为可选字段，结合 `Browser.downloadProgress` 状态与目录扫描识别落盘文件，并实时检查单文件与总大小配额（超限即中止并清理）；
   - 通过 `Storage.getCookies`/`Storage.setCookies` + origin `localStorage` 导出/恢复 `storageState` JSON。
4. **完整 Actionability / Auto-Wait 定位器、快捷键与动作取消 (`cdp/locator.js`, `cdp/input.rs`)**：
   - 支持 CSS 选择器、`text=...`、`role=...[name=...]` 定位；
   - 点击/输入前轮询等待元素挂载、可见、滚动入视口、**连续两帧边界框稳定（bounding-box stability）**以及 **`document.elementFromPoint` 命中目标非遮挡检查**，再由 Rust 端调用 CDP `Input.dispatchMouseEvent` / `Input.insertText` / `Input.dispatchKeyEvent` 发出真实浏览器事件；
   - **文本输入 (`type`)**：支持 `clear_first`（先 `Ctrl+a` + `Backspace`）与 `submit`（输入后 `Enter`）；ASCII 逐键走 `Input.dispatchKeyEvent`，中文/Emoji/多行文本走 CDP 原生 `Input.insertText`；
   - **快捷键与取消闭环 (`press` / `key_down` / `key_up` / `POST /v1/actions/{action_id}:cancel`)**：跨平台键名映射（`Mod` -> `Control`），精确填充 CDP `modifiers` 位掩码；维护 `active_action` 与 `held_keys`，收到 `:cancel` 时立即触发 `CancellationToken` 中止等待/下载并释放所有已按下修饰键，若动作在取消到达前已完成则返回真实终态；
   - `snapshot` 结合 `Accessibility.getFullAXTree` 与页面 title/URL 生成紧凑可访问性树。
5. **强制鉴权、受控单解析出口代理 (`egress_proxy.rs`) 与浏览器内核级本地 scheme 封堵**：
   - 启动时检查 `--require-init-stamp /run/agent-init/ready`（未就绪直接拒绝启动）；仅连接经 UID 校验的 `127.0.0.1:9222`，绝不向外透传 raw CDP；
   - **强制校验 `X-Agent-Guest-Token`**（`--token-file /run/agentui/guest.token`，常量时间比对；仅 `/healthz` 免鉴权；未配置前所有 `/v1/*` 返回 `503 TOKEN_NOT_PROVISIONED`）；
   - **策略版本感知与隧道即时收口**：启动默认 `default_deny`（未推策略前动作返 `503 POLICY_NOT_PROVISIONED`），`GET /v1/auth/verify` 返回 `{ ok, policy_version }`；当收到 `PUT /v1/policy` 更新策略时，受控代理在返回 `200` 确认前**立即中断并关闭所有不再符合新策略的活跃 `CONNECT`/WebSocket/HTTP 隧道**；
   - **受控出口代理 (`127.0.0.1:893`) 承担强制网络边界**：单次 DNS 解析 + 校验全部解析 IP（拒绝 RFC1918/loopback/metadata/link-local/CGNAT）+ 直接连固定 `SocketAddr`（彻底消除 DNS rebinding 与 CORS 预检漏网）；生产默认禁 loopback，测试环境仅通过精确 `AGENT_TEST_ALLOW_LOOPBACK_ORIGINS` 白名单放行单一 `scheme://host:port`；
   - **浏览器内核级本地 scheme 封堵 + 页面级 CDP `Fetch`**：模板/Docker 写入 `/etc/chromium/policies/managed/agent-sandbox.json` 设置 `URLBlocklist: ["file://*", "chrome://*", "devtools://*"]`（即使 CDP 断开也由 Chromium 内核拦截），CDP `Fetch.enable` 作为补充友好诊断层保留。

---

### Component 4: Guest Computer 服务 (`agent-execution/crates/computerd`)

#### [NEW] `agent-execution/crates/computerd/Cargo.toml`
#### [NEW] `agent-execution/crates/computerd/src/{lib.rs, main.rs, backend.rs, x11.rs, frame.rs, server.rs}`

纯 Rust 桌面观察与输入注入守护进程，以 `agentui` 运行，默认监听特权端口 `0.0.0.0:892`（`CommandBridgeOnly` 模式可配置 `--bind 127.0.0.1:892`，权限 `0750 root:agentui` + `cap_net_bind_service=+ep`）：

1. **`ComputerBackend` 异步 Trait**（完整表达公开协议与取消能力）：
   ```rust
   #[async_trait]
   pub trait ComputerBackend: Send + Sync {
       async fn capture_raw(&self) -> Result<RawFrame, ComputerError>;
       async fn move_mouse(&self, x: u32, y: u32) -> Result<(), ComputerError>;
       async fn click(&self, x: u32, y: u32, button: MouseButton, count: u8) -> Result<(), ComputerError>;
       async fn drag(&self, from: (u32, u32), to: (u32, u32), button: MouseButton, cancel: CancellationToken) -> Result<(), ComputerError>;
       async fn type_text(&self, opts: TypeTextOptions, cancel: CancellationToken) -> Result<(), ComputerError>;
       async fn key_combo(&self, combo: &str, repeat: u32, hold_ms: u64, cancel: CancellationToken) -> Result<(), ComputerError>;
       async fn key_down(&self, key: &str) -> Result<(), ComputerError>;
       async fn key_up(&self, key: &str) -> Result<(), ComputerError>;
       async fn release_all_held_keys(&self) -> Result<(), ComputerError>;
       async fn scroll(&self, x: u32, y: u32, dx: i32, dy: i32) -> Result<(), ComputerError>;
       async fn clipboard_read(&self) -> Result<String, ComputerError>;
       async fn clipboard_write(&self, text: &str) -> Result<(), ComputerError>;
       async fn screen_size(&self) -> Result<(u32, u32), ComputerError>;
   }
   ```
2. **纯 Rust X11 后端 (`x11.rs`)、强制鉴权与取消闭环**：
   - 启动时检查 `--require-init-stamp /run/agent-init/ready`（未初始化完成直接拒绝启动）；使用 `x11rb` (`features = ["xtest"]`) 连接 `DISPLAY`（默认 `:99`，通过 `XAUTHORITY=/run/agentbrowser/Xauthority` 认证，只读共享给 `agentui`），在**单一独占 X11 工作线程**上串行执行所有帧捕获、围栏比对与输入注入；
   - 所有 `/v1/*` 端点**强制校验 `X-Agent-Guest-Token`**（`--token-file /run/agentui/guest.token`，未就绪返回 `503 TOKEN_NOT_PROVISIONED`，提供 `/v1/auth/verify` 与 `POST /v1/actions/{action_id}:cancel`，仅 `/healthz` 免鉴权）；收到 `:cancel` 时立即中止拖拽/长输入/采样并调用 `release_all_held_keys()` 后才回复完成；
   - **截图**：`xproto::get_image(Z_PIXMAP, root_window)` 读取 BGRA/BGRX 像素转 PNG，同时读取 `_NET_ACTIVE_WINDOW` 活动窗口 ID、标题与几何信息；
   - **快捷键与按键保持**：`GetKeyboardMapping` 动态解析 keysym → keycode，规范化 `Ctrl`/`Alt`/`Shift`/`Meta` 与 `Mod -> Ctrl`，支持 `repeat`/`hold_ms`/`key_down`/`key_up`，异常/取消/超时自动释放 `held_keys`；
   - **文本输入与剪贴板**：`mode = auto` 时短 ASCII 走 XTest 逐键注入，中文/Emoji/多行文本走安全剪贴板注入（备份原剪贴板 → 写 X11 `CLIPBOARD` → 发送 `Ctrl+v` 或自定义 `paste_shortcut` → 等待粘贴落地延迟如 `150ms` 且未被取消后按 `restore_clipboard` 决定是否恢复；显式 `clipboard_write` 永不回滚）；大小上限 1 MiB 且审计脱敏。
3. **跨重启一致的代际帧围栏 (`frame.rs`)**：
   - `computerd` 每次进程启动生成随机 64-bit `boot_epoch`，帧标识为 **`FrameToken = frm_{boot_epoch}_{seq}`**（单调递增）；
   - **原子单线程校验+注入**：写操作在同一 X11 串行线程内连续执行“实时采帧 → 校验围栏 → 注入输入”（中间无并发竞态窗口）；
   - 三种 `frame_fence` 模式：
     - **`smart`（默认，免疫 GIF/视频/光标闪烁）** 与 **`strict`** 均**要求必须提供 `expected_frame_id`**：若基线缺失（`missing_baseline`）、`boot_epoch` 不匹配（daemon 重启或 VM 替换 `generation_mismatch`）、或目标帧已被环形缓冲淘汰（`frame_evicted`），**一律 fail-closed 拒绝注入**并返回 `409 STALE_FRAME`；基线有效时，`smart` 检查活动窗口变化 / 96×96 px 目标 ROI 变化 > `5%` / 全屏 160×100 下采样变化 > `25%`，`strict` 检查整屏精确 SHA-256；
     - **`none`**：显式跳过基线检查（用于视频控制、纯盲打或连续滚屏）。
4. **动作期与动作后画面捕获策略 (`capture.rs`)**：
   - **`post_action_settled`（默认）**：动作注入后等 `150ms`，再每 `150ms` 采帧直至连续两帧差异 `< 1%` 或达到 `settle_timeout_ms`（默认 `1500ms`，超时标注 `settled: false`）；
   - **`keyframes`（覆盖动作执行期间 + 动作后）**：在动作开始注入**之前**启动后台采帧任务（按 `interval_ms` 采样并自动跳过冗余帧），覆盖长拖拽/动画全过程，动作结束后再收尾采帧，最多返回 `max_frames`（默认 5）张关键帧 `art_*`；
   - **`before_and_after`**：返回动作前基线帧 + 动作后稳定帧 + `diff_ratio` / `changed_bbox`；
   - **`none`**：关闭自动截图。

---

### Component 5: Guest CLI Bridge (`agent-execution/crates/guest-ctl`)

#### [NEW] `agent-execution/crates/guest-ctl/Cargo.toml`
#### [NEW] `agent-execution/crates/guest-ctl/src/main.rs`

极薄纯 Rust CLI（编译产物 ~2–4 MiB，权限 `0750 root:agentui`），用于 **Command Bridge 降级模式**：
- **固定服务/固定操作白名单（消除任意端口/路径暴露，解决首次探活无 token 死锁与 UI 取消）**：
  - 按 `--service` 硬编码目标特权回环地址：`browser -> 127.0.0.1:891`、`computer -> 127.0.0.1:892`（绝不接受外部 `--port`/`--path` 参数）；
  - 仅暴露 5 个固定 `--op` 操作：
    - `health`：`GET /healthz`（**显式免读 `guest.token`、无需 `--request-file`**，供 Gateway 在首次配置令牌前完成探活）；
    - `verify-auth`：`GET /v1/auth/verify`（读取 `/run/agentui/guest.token`，返回 `{ ok, policy_version }`）；
    - `set-policy`：`PUT /v1/policy`（仅 `browser`，读取 token 与 `--request-file`）；
    - `action`：`POST /v1/browser/action` 或 `POST /v1/computer/action`（读取 token 与 `--request-file`）；
    - `cancel`：`POST /v1/actions/{action_id}:cancel`（读取 token 与 `--action-id`，用于 Bridge 模式下的 UI 取消闭环）。
- **规避 SSE `stdin` EOF 与大响应截断风险（请求/大响应双文件暂存 + 孤儿清理）**：
  1. Gateway 保留 SSE 执行路径，生成**安全的随机文件名**（`req_{uuidv7}.json`，绝不直接拼接外部 `call_id`），先通过 SPACE Native `files:write`（`user = "agentui"`, `parents = true`）写入 `/run/agentui/req/req_{uuidv7}.json`（`/run/agentui` 权限 `0700 agentui:agentui`）；若后续 `createCommand`/attach 失败，Gateway 主动 `files:remove` 清理该暂存文件；
  2. 以 `user = "agentui"` 运行 `agent-guest-ctl --service browser|computer --op action --request-file /run/agentui/req/req_{uuidv7}.json --unlink-request`；
  3. **有界大响应文件传输**：响应 ≤ 64 KiB 直接输出紧凑 JSON（含 `status_code` 与 body）；若响应 > 64 KiB（如截屏 PNG），`agent-guest-ctl` 将完整响应写入 `/run/agentui/resp/resp_{uuidv7}.json`（上限 16 MiB 对齐 SPACE `files:read`）并在 stdout 输出小信封 `{"response_file": "...", "sha256": "...", "size_bytes": ...}`，Gateway 经 `files:read`（`user = "agentui"`）拉取校验 SHA-256 后立即 `files:remove`（daemon 亦定时清扫 `/run/agentui/{req,resp}` 超过 10 分钟的孤儿文件），严格区分 CLI 退出码、guest 动作结果与响应完整性；
  4. **关于 `CommandBridgeOnly` 绑定模式**：双模默认配置 daemon 绑定 `0.0.0.0:891/892` 以支持 Port Session；若部署为严格 `CommandBridgeOnly`，通过模板/启动参数显式配置 `--bind 127.0.0.1:891/892` 仅监听回环。
- **关于 SPACE API 级别说明**：`CREATE_PORT_SESSION` 与 `WRITE_FILE`/`READ_FILE`（[routes.rs](./crates/l20_domain/public/api/src/routes.rs#L211-L220)）均属已完整实现、默认开放的 `Incubating` 接口；Command Bridge 依赖 **M1 `createCommand + SSE` + Incubating `files:*`**，用于兼容策略禁用 `port-sessions` 的集群。

---

### Component 6: Agent Tool Gateway (`agent-execution/crates/gateway`)

#### [NEW] `agent-execution/crates/gateway/Cargo.toml`
#### [NEW] `agent-execution/crates/gateway/src/{lib.rs, main.rs, config.rs, state.rs, api.rs, mcp.rs, workspace.rs, transport.rs, artifacts.rs, policy.rs, audit.rs, tools/mod.rs, tools/run_code.rs, tools/run_browser.rs, tools/run_computer.rs}`
#### [NEW] `agent-execution/crates/gateway/src/bin/export_schemas.rs`

核心控制面与编排服务：

1. **Workspace & Session Manager (`workspace.rs`)**：
   - **首版部署形态**：明确为**单 Gateway 实例 + SQLite（`sqlx`）**，通过进程内并发原语 + SQLite 事务保障强一致（表结构与 trait 保持兼容后续迁移 PostgreSQL 多实例）；存储表：`workspaces`, `workspace_sandboxes`, `tool_calls`, `browser_sessions`, `computer_sessions`, `artifacts`, `audit_events`；
   - **首次绑定与双 VM 状态收口**：
     - `workspaces` 表以 `UNIQUE(session_id)` 事务性绑定 `1 AgentSession -> 1 Workspace`；
     - `workspace_sandboxes(workspace_id, role ['unified'|'code'|'ui'], sandbox_id, state, create_idempotency_key, pending_operation_id)` 记录每台沙箱的独立身份、稳定幂等键（如 `ws-create:{workspace_id}:{role}`、`ws-wake:{workspace_id}:{role}:{epoch}`）与待轮询 `operation_id`；在 `IsolatedByTool` 双 VM 模式下，若一台成功另一台失败，持久化部分状态并回滚/清理已建沙箱，唤醒与删除均按角色幂等重试直至收口；
   - **生命周期门控锁（`workspace_lifecycle_rwlock`）与 UI 互斥锁（`ui_mutex`）**：
     - 工具调用全程持有 `workspace_lifecycle_rwlock` 共享读锁（检查状态 `Active` 并计入 `in_flight_calls`）；显式 `pause`/`suspend`/`delete` 先将状态切为 `Draining`/`Deleting` 拒绝新准入，获取独占写锁（取消或等待在途调用终止）后再调用 SPACE 生命周期操作，彻底消除“刚通过就绪校验就被删除”的竞态；
     - `ui_mutex` 按 `workspace_id` 串行化 `run_browser`/`run_computer` 的 UI 写操作；取消/超时时须等待 guest `:cancel` 确认动作终止并释放 `held_keys` 后（或确认超时后标记会话需重建）才释放 `ui_mutex`；`run_code` 不受 `ui_mutex` 阻塞；
   - **默认关闭的自动休眠/删除开关**：遵循 [AGENTS.md](./AGENTS.md#L44)，Gateway 侧自动空闲休眠与自动 TTL 删除默认关闭（`auto_idle_lifecycle_enabled = false`）；
   - **Per-VM 串行就绪门控、令牌配置/恢复与策略版本校验（`per_sandbox_init_mutex`）**：
     - 冷创建、base-snapshot 认领、suspend/wake 恢复或收到 `503 TOKEN_NOT_PROVISIONED`/`POLICY_NOT_PROVISIONED` 时串行执行：等 `/healthz`（Port Session 或 Bridge 免令牌 `health`）→ 写入 `/run/agentui/guest.token` → 调用双方 `/v1/auth/verify` 并单独校验 `browserd` 的 `policy_version == expected_workspace_policy_version`（失配立即 `PUT /v1/policy` 并复验）→ 放行业务调用；
   - **全工具发送前原子防重状态机与脱敏白名单重放（覆盖 `run_code` / `run_browser` / `run_computer`）**：
     - 1. 收到调用时计算 `(tool, session_id, workspace_id, canonical_input_json)` 的 SHA-256 作为 `request_fingerprint`，以 `UNIQUE(call_id)` 写入 `tool_calls(Admitted)`；
     - 2. 完成本地校验、策略/配额检查、端口会话提前续期与 VM 就绪门控（仍为 `Admitted`）；
     - 3. **在首次可能修改 guest/SPACE 状态的请求发出前**（包含 `run_code` 的 `files:write_batch`、`import_artifacts`、脚本暂存、`createCommand`，以及 `browser`/`computer` 的 `action`），**先原子提交 `Admitted -> Dispatched`**（`Dispatched` 严格定义为“可能已发送”）；
     - 4. 同 `call_id` 再次到达时：`request_fingerprint` 不同 → `409 IDEMPOTENCY_CONFLICT`；`Admitted` 无活跃执行者 → 安全续跑；`Dispatched` 活跃中 → `409 IN_FLIGHT`，重启后遗留且无可查 `process_id` → 收口为 `Indeterminate` (`OUTCOME_UNKNOWN`, `retryable: false`) 永不自动重发；终态 → 按脱敏白名单重放；
     - **脱敏落盘显式白名单（`replay_sensitive_payloads = false` 默认开启）**：严禁落盘完整 URL（`path`/`query`/`fragment`/`userinfo`）、原始 stdout/stderr、页面 HTML/AX、cookies/localStorage、剪贴板明文、输入文本；仅保留显式白名单元数据（浏览器仅留 `url_origin = scheme://host[:port]`），重放置 `redacted_on_replay: true`；可选加密重放的 TTL 清理**只清空 `encrypted_payload` 列，永久保留 `tool_calls` 主记录防重**。
2. **双模 Guest Transport (`transport.rs`)**：
   - `GuestTransportMode`: `Auto`（优先 `PortSessionProxy`，不可用自动降级 `CommandBridge`）、`PortSessionOnly`、`CommandBridgeOnly`；
   - **主动提前续期 + 严格禁止盲目重发写动作**：按 `session.expires_at` 与 `attach.expires_at` 两个独立时间边界在 `Admitted` 阶段提前续期（剩余 < 60s 主动重建 `port-session`）；一旦 `Dispatched` 发出写动作，**任何 401/404/断线/超时均绝不盲目重发**（因 SPACE Data Plane 会原样转发 guest 响应，无法安全区分上游 401/404 来源），直接收口 `Indeterminate`；仅对无副作用只读探针（`/healthz`、`/v1/auth/verify`、`observe`）允许刷新会话后重试。
3. **三类工具执行器 (`tools/`)**：
   - **`run_code.rs`**：支持 `import_artifacts` 与 `files` 预写（校验 `write_batch` ≤ 3 MiB、单文件 ≤ 16 MiB）；**默认将源代码经 `files:write` 写入 guest 临时脚本 `/home/user/workspace/.agent-run/run_{uuidv7}.{py,sh,js}` 后以简短 argv 执行并在结束后清理**（规避 SPACE `adapter_state` 保存源码与 256 KiB argv 上限）；进程内辅以 `prlimit` 与 `oom_score_adj=500` 配合模板 `space-workloads.service.d` 聚合限额；两层超时；区分 `output_complete` 与各类截断原因；取消执行 `SIGTERM` → grace → `SIGKILL`；`ToolUsage` 区分调用实测与 `sandbox_snapshot` 观测值。
   - **`run_browser.rs`**：支持 `import_artifacts` 导入至受保护上传目录；通过 `PUT /v1/policy` 下发并核对 `policy_version`；透传 `action_id` 支持运行中 `:cancel`；将受保护下载目录文件与截图经 `files:read` 或响应写入 Artifact Store 返回 `ArtifactRef`。
   - **`run_computer.rs`**：帧率限流与 `max_frame_bytes`；透传带代际的 `expected_frame_id`（`FrameToken`）与 `action_id` 支持运行中 `:cancel`；将 `observe` / `post_action_settled` / `keyframes` / `before_and_after` 截图写入 Artifact Store。
4. **策略引擎与配额 (`policy.rs`)**：
   - 编译 SPACE `NetworkPolicyV1` 与 `browserd` 受控出口代理策略；校验 SPACE 文件/命令硬上限（3 MiB batch / 16 MiB 单文件 / 256 KiB argv / Artifact 提取总额度）与工具配额。
5. **Artifact Store (`artifacts.rs`)**：
   - `ArtifactStore` trait + 本地内容寻址存储（`art_{uuidv7}` + SHA-256 + MIME + size），支持下载（`GET /v1/artifacts/{artifact_id}`）与跨沙箱导入（`import_artifacts`）。
6. **审计与可观测性 (`audit.rs`)**：
   - 结构化 JSON `tracing` + `audit_events` 表记录（零敏感明文落盘）。
7. **鉴权边界与 HTTP + MCP 双接口 (`auth.rs`, `api.rs`, `mcp.rs`)**：
   - **安全暴露边界**：非 loopback 生产部署须经反代/网关终止 TLS；HTTP 与 MCP `/mcp` 共用 Gateway Bearer（`GATEWAY_API_TOKENS`，常量时间比对，覆盖全部业务端点，仅 `/healthz`/`/readyz` 可选免鉴权）；`/mcp` Streamable HTTP **强制校验 `Origin` 头**防 DNS rebinding；`--mcp-stdio` 限定本地可信进程边界；HTTP 409/4xx 与 MCP `isError: true` 返回同一结构化 `ToolError` 业务错误码。
   - **HTTP API（兼容 `matchit 0.8.4`，遵循 SPACE [processes.rs:207](./crates/l40_api/api/src/routes/public/processes.rs#L207) 整段捕获解析动作）**：
     - `POST /v1/tools/call`（接受可选 `call_id` 或 `Idempotency-Key` 头）
     - 公开路径 `POST /v1/tools/calls/{call_id}:cancel`（Axum 内部注册 `/v1/tools/calls/{call_id_and_action}` 后 `rsplit_once(':')` 解析）
     - `GET /v1/tools/schemas`
     - `POST /v1/workspaces`, `GET /v1/workspaces/{id}`, 公开路径 `POST /v1/workspaces/{id}:pause|:suspend|:wake`（内部注册 `/v1/workspaces/{id_and_action}` 解析）, `DELETE /v1/workspaces/{id}`
     - `GET /v1/artifacts/{artifact_id}`, `GET /healthz`, `GET /readyz`
   - **MCP Server（`rmcp`）**：
     - 暴露 `run_code`、`run_browser`、`run_computer`（Schema 与 HTTP 100% 一致，含可选 `call_id`）；
     - 订阅 MCP `notifications/cancelled` 并通过 `RequestId -> call_id` 映射至同一取消状态机；支持 `--mcp-stdio` 与 HTTP `/mcp` Streamable HTTP。

---

### Component 7: SPACE 模拟服务与 Docker Linux 桌面 E2E 环境

#### [NEW] `agent-execution/crates/mock-space/{Cargo.toml, src/{lib.rs, main.rs, state.rs, routes.rs, executor.rs}}`
- 完整实现 SPACE Native `/v1` Control Plane + Data Plane 协议子集：
  - `/v1/sandboxes`（create/get/list/patch/delete/`:pause`/`:suspend`/`:wake`/`:start`/`:stop`/`stats`/`network-policy`）
  - `/v1/operations/{id}`
  - `/v1/sandboxes/{id}/commands` + `/v1/sessions/{sid}/events`（真实 SSE `stdout`/`stderr`/`process_exited` + `Last-Event-ID` + `Accept: text/event-stream`）
  - `/v1/sandboxes/{id}/processes` + `:signal` + `:kill` + 退出保留窗口
  - `/v1/sandboxes/{id}/files:{stat,list,read,write,write_batch,mkdir,remove,rename}`
  - `/v1/sandboxes/{id}/port-sessions` + `/v1/sessions/{sid}/proxy/{*path}`（剥离 auth 头并透传到注册的后端端口，且可配置为关闭 port-sessions 以测试 Command Bridge 自动降级！）
  - 两种执行后端：
    1. **`LocalProcessBackend`**：用于 `cargo test` 单元/集成/契约测试（纯内存+临时目录，秒级跑完）；
    2. **`DockerSandboxBackend`**：将命令与文件/端口路由到真实的 Linux Docker 桌面容器，用于在 macOS 上跑通真实 Chromium + Xvfb + `browserd` + `computerd` 端到端闭环！

#### [NEW] `agent-execution/docker/agent-sandbox-dev/{Dockerfile, entrypoint.sh}`
- 基于 Ubuntu 24.04，多阶段构建编译 Linux 版 `agent-browserd`、`agent-computerd`、`agent-guest-ctl`（赋予 `0750 root:agentui` 与 `setcap cap_net_bind_service=+ep`）；
- 安装 `xvfb`、`openbox`、`xclip`、`fonts-noto-core`、`nftables`、`xauth`、`libcap2-bin`、Chromium（安装至 `root:root 0755 /opt/space-chromium`）与 `/etc/chromium/policies/managed/agent-sandbox.json`（`URLBlocklist` 封死 `file://`/`chrome://`/`devtools://`）、Python 3、Node.js 20；
- **真实复现三 UID、监听端归属、防火墙与安全边界**：
  - 创建 `user`（无 sudo）、`agentbrowser`、`agentui` 与共享工作组 `agentws`；
  - `entrypoint.sh` 执行与 `agent-sandbox-init.service` 相同的初始化脚本：创建 `/run/agentui/{req,resp}`（`0700 agentui:agentui`）、`/run/agentbrowser`（`0750 agentbrowser:agentui`）、`/var/lib/agentbrowser/downloads`（`0750 agentbrowser:agentui`）、生成受保护 `/run/agentbrowser/Xauthority`（`0640 agentbrowser:agentui`）、加载本地 `nftables`（容器带 `--cap-add=NET_ADMIN`，规则加载失败直接非零退出）、写入 `/run/agent-init/ready`；
  - 分别以 `agentbrowser` 启动 `Xvfb :99 -auth /run/agentbrowser/Xauthority +extension XTEST`（无 `-ac`）、`openbox`、headed Chromium（显式设置 `XAUTHORITY=/run/agentbrowser/Xauthority` 与 `--proxy-server=http://127.0.0.1:893 --proxy-bypass-list=<-loopback> --remote-debugging-address=127.0.0.1 --remote-debugging-port=9222`），以 `agentui` 启动 `agent-browserd :891`（含受控出口代理 `:893`）与 `agent-computerd :892`，并以 `user` + `prlimit` 运行 `run_code`。

---

### Component 8: SPACE Firecracker 生产模板配方与 TAR Blob 发布工具

#### [NEW] [agent-sandbox.toml](./templates/firecracker/recipes/agent-sandbox.toml)

基于仓库已有 [agent-browser.toml](./templates/firecracker/recipes/agent-browser.toml)（构建时通过 `agent-browser@<digest>` 锁定父模板精确摘要），增量添加：
1. 安装 `xvfb`、`openbox`、`xclip`、`fonts-noto-core`、`nftables`、`xauth`、`libcap2-bin`（沿用 `agent-browser.toml` 的 dated `APT_SNAPSHOT` 锁定机制）；
2. **Root 只读 Chromium、三 UID 隔离与监听端归属加固**：
   - **撤销继承的免密 sudo**：`rm -f /etc/sudoers.d/user` 并从 `sudo` 组移除 `user`；
   - **重定位完整 Chromium 发行目录至 root 只读路径**：将 `/home/user/.cache/ms-playwright/chromium-*` 复制至 `/opt/space-chromium/`（`chown -R root:root && chmod -R a+rX,go-w`），重建 `/usr/local/bin/space-chromium`，清理 `/home/user/.cache/ms-playwright`；写入 `/etc/chromium/policies/managed/agent-sandbox.json` 封死 `file://`/`chrome://`/`devtools://`；
   - **三套独立 UID**：`user`（`run_code`）、`agentbrowser`（`xvfb`/`openbox`/`Chromium`，拥有 `/var/lib/agentbrowser/{browser-profile,downloads}` 与 `/run/agentbrowser`）、`agentui`（`browserd`+出口代理/`computerd`/`agent-guest-ctl`，独占 `0700` `/run/agentui/{req,resp}`）；
   - **空间与聚合资源限额**：为 `/tmp` 配置有界 `tmpfs`（`512M`）；安装 `/etc/systemd/system/space-workloads.service.d/10-agent-limits.conf` 设置 `MemoryMax=50%`, `TasksMax=512`, `CPUWeight=50`（利用 SPACE 已有 [space-workloads.service](./templates/firecracker/seed/rootfs-builder.sh#L661-L686)，不触碰被 `check.sh` 禁止的 `space-runtime@*.service.d`）；
3. **强制前置冷启动初始化 (`agent-sandbox-init.service`) 同步门控 `spaced` 与 5 个应用**：
   - 安装 `/etc/systemd/system/agent-sandbox-init.service`（`Type=oneshot`, `RemainAfterExit=yes`, `After=local-fs.target`, `Before=spaced.service space.target`），建立 **`/etc/systemd/system/spaced.service.d/10-agent-init.conf`**（`Requires=agent-sandbox-init.service`, `After=agent-sandbox-init.service`）及 `space.target.requires/agent-sandbox-init.service`；
   - 初始化脚本 `set -eu` 原子创建运行目录与 `/run/agentbrowser/Xauthority`、加载 `/etc/nftables.d/agent-sandbox.nft`（`lo:9222` 仅 `agentui`/`agentbrowser`，`lo:893` 仅 `agentbrowser`，`lo:891/892` **仅 `agentui`**，DROP `agentbrowser` 一切绕过代理直连流量），仅在全部成功后写入 `/run/agent-init/ready`；
   - 5 个应用均经 `exec-after-init` 或 `--require-init-stamp /run/agent-init/ready` 校验印章，初始化失败时 `spaced` 与 5 个应用全部拒绝启动；
4. 复制编译好的 Linux 二进制 `/usr/local/bin/agent-browserd`、`/usr/local/bin/agent-computerd`、`/usr/local/bin/agent-guest-ctl`（`chown root:agentui && chmod 0750`，对 `browserd`/`computerd` 施加 `setcap cap_net_bind_service=+ep` 锁定特权端口 `891`/`892`/`893` 归属）；
5. 使用 Native Template Runtime `schema_version = 2`（[native-template-runtime.md](./docs/native-template-runtime.md)）声明 5 个并发 systemd app：
   - `xvfb`（`user = "agentbrowser"`, `exec-after-init -- Xvfb :99 -screen 0 1440x900x24 -auth /run/agentbrowser/Xauthority +extension XTEST`, readiness `/tmp/.X11-unix/X99`）
   - `wm`（`user = "agentbrowser"`, `exec-after-init --wait-x11 /tmp/.X11-unix/X99 -- openbox`, `DISPLAY=:99`, `XAUTHORITY=/run/agentbrowser/Xauthority`, `best-effort`）
   - `browser`（`user = "agentbrowser"`, `exec-after-init --wait-x11 /tmp/.X11-unix/X99 -- /usr/local/bin/space-chromium --display=:99 --no-sandbox --disable-dev-shm-usage --proxy-server=http://127.0.0.1:893 --proxy-bypass-list=<-loopback> --remote-debugging-address=127.0.0.1 --remote-debugging-port=9222 --user-data-dir=/var/lib/agentbrowser/browser-profile ...`, env 显式含 `XAUTHORITY=/run/agentbrowser/Xauthority`, `required`, readiness `http://127.0.0.1:9222/json/version`）
   - `browserd`（`user = "agentui"`, `/usr/local/bin/agent-browserd --require-init-stamp /run/agent-init/ready --bind 0.0.0.0:891 --proxy-bind 127.0.0.1:893 --cdp-url http://127.0.0.1:9222 --token-file /run/agentui/guest.token`, `required`, readiness `http://127.0.0.1:891/healthz`）
   - `computerd`（`user = "agentui"`, `/usr/local/bin/agent-computerd --require-init-stamp /run/agent-init/ready --bind 0.0.0.0:892 --display :99 --xauthority /run/agentbrowser/Xauthority --token-file /run/agentui/guest.token`, `required`, readiness `http://127.0.0.1:892/healthz`）

#### [NEW] `agent-execution/crates/gateway/src/bin/publish_template.rs`
- 核实 [templates.rs](./crates/l40_api/api/src/routes/admin/templates.rs#L1335)（2 MiB 默认 JSON 上限）、[build/mgr/engine/src/lib.rs](./crates/l40_api/build/mgr/engine/src/lib.rs#L2245-L2300)（`BlobSha256` 按 TAR 解包并按 `source_path` 提取）及 [space-build-manager-local/values.yaml](./infra/space/kind/charts/space-build-manager-local/values.yaml#L16-L39)（`build-manager` gRPC 仅对内部 TLS 与授权身份 `space-builder-node-api` / 授权 operator 开放）：
  1. `publish_template pack` 将 3 个 Linux 二进制打包为确定性 TAR（`bin/agent-browserd`、`bin/agent-computerd`、`bin/agent-guest-ctl`）；
  2. 由具备内部 TLS 凭据的授权 operator/CI 环境经 `build-manager` `UploadBlob`（与 [space-buildmgr](./crates/l50_app/build/mgr/cli/src/main.rs#L244-L298) 同源，或 ECW 模板上传通道）将 TAR 上传至目标 builder 节点的 blob store 取得 `blob_sha256`；
  3. `publish_template submit --base agent-browser@<digest> --blob-sha256 <sha256>` 将 [agent-sandbox.toml](./templates/firecracker/recipes/agent-sandbox.toml) 转为紧凑 JSON `TemplateBuildRequest`（仅数 KiB，3 个 `copy` 步骤填写 `blob_sha256` + `source_path`），提交 `POST /admin/api/v1/templates/agent-sandbox/builds`（可选 `--publish-tag latest` 或直接输出不可变 `content_hash`）。

---

## 分阶段实施顺序

1. **阶段 1 — 基础脚手架与共享协议**：创建 `agent-execution/` Cargo workspace、`agent-sandbox-protocol`、`export-schemas` 工具与 `schemas/*.json`。
2. **阶段 2 — SPACE Client 与 Mock SPACE**：实现 `agent-space-client`（全部 Native `/v1` 操作 + SSE + Port Proxy + `NetworkPolicyV1`）与 `agent-mock-space`，完成协议契约测试。
3. **阶段 3 — Tool Gateway 核心与 `run_code`**：实现 SQLite Workspace/Session Manager、Artifact Store、Policy/Quota 引擎、Audit、HTTP + `rmcp` MCP Server 与 `run_code`（含超时、取消、幂等、输出截断、文件持久性）。
4. **阶段 4 — 纯 Rust `browserd` 与 `run_browser`**：实现 `cdp` Transport/Session/Locator/AX Snapshot/Download/storageState、`agent-guest-ctl`、Gateway 双模通道（Port Session Proxy + Command Bridge 自动降级）与 `run_browser`。
5. **阶段 5 — 纯 Rust `computerd` 与 `run_computer`**：实现 `x11rb` 截屏/XTest 输入注入/剪贴板、`frame_id` 围栏与 `STALE_FRAME` 防竞态、Gateway `run_computer` 集成。
6. **阶段 6 — 模板配方、发布工具、Docker E2E 与全矩阵验收**：编写 `templates/firecracker/recipes/agent-sandbox.toml`、`publish_template` 转换发布工具与 `docker/agent-sandbox-dev/`，跑通 **20 项**自动化验收测试与真实 Linux 容器三工具协同 E2E 测试，并验证 SPACE 根仓库 `cargo arch` 零破坏。

---

## Verification Plan

### 第一层：纯 Rust 单元、契约与集成测试（本机 `cargo test` 直接运行）

```bash
# 1. 在独立 workspace 下编译、lint、导出 schema 并运行全部单元与契约测试
cd agent-execution
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run -p agent-tool-gateway --bin export-schemas -- --check

# 2. 验证未破坏 SPACE 主仓库的架构检查
cd ..
cargo arch
```

覆盖完整 **20 项**验收矩阵（明确划分三层证据归属；Tier 1 的 `agent-mock-space` 线缆 fixture 严格对照 SPACE `crates/l20_domain/public/api`、`m1_openapi_baseline.json` 与 `examples/first_sandbox.py` 校验，避免客户端与 Mock 共同接受错误结构）：

| # | 测试用例 | 证据归属 | 验证目标 |
|---|---|---|---|
| 1 | Sandbox create + operation poll | Tier 1 + Tier 3 | 202 → operation `succeeded` → sandbox `running`；创建失败返回 `sandbox_id: null` |
| 2 | `run_code` Python / Shell / Node & file-staged source | Tier 1 + Tier 2 | 文件暂存源码执行（不塞入 argv）、exit 0、`output_complete: true`、HTTP & MCP 一致 |
| 3 | `run_code` timeout | Tier 1 + Tier 2 | 两层 deadline 触发 `:signal`/`:kill`，返回 `TIMEOUT` |
| 4 | Code & UI cancel (HTTP + MCP) | Tier 1 + Tier 2 | `:cancel`（含 `matchit` 路径解析）与 MCP `notifications/cancelled` 取消运行中代码或 UI 动作；UI 须确认 guest 停止并释放 `held_keys` 后再放 `ui_mutex`；已完成动作保留真实结果 |
| 5 | Persistent workspace & Artifact import | Tier 1 + Tier 2 | 同 session 连续 `run_code` 读写共享文件；双 VM 经 `import_artifacts` 跨沙箱交换文件 |
| 6 | `run_browser` navigate, actionability & snapshot | Tier 1 + Tier 2 | 真实 Chromium URL/title/AX snapshot + 坐标稳定性与 `elementFromPoint` 遮挡检查 |
| 7 | `run_browser` BrowserContext 隔离与重启恢复 | Tier 1 + Tier 2 | 双 context cookie 隔离；`browserd` 重启后 `Target.getTargets` 恢复存活 context；Chromium 重启后旧 ID 返回 `SESSION_EXPIRED` |
| 8 | `run_browser` screenshot & protected download | Tier 1 + Tier 2 | 下载落盘受保护目录 `/var/lib/agentbrowser/downloads`，与截图均转为 `art_*` 且 SHA-256 一致 |
| 9 | `run_computer` observe, click & generation token | Tier 1 + Tier 2 | `observe` 返回 `FrameToken = frm_{boot_epoch}_{seq}`；点击后递增并返回稳定截图 |
| 10 | `run_computer` stale/missing/evicted/cross-gen frame | Tier 1 + Tier 2 | 缺基线、过期、环形缓冲淘汰、daemon 重启跨代际均 fail-closed 返回 `STALE_FRAME` 且不注入 |
| 11 | Network/SSRF, Controlled Proxy & Chromium Policy | Tier 1 + Tier 2 Docker 实证 | 合规 `NetworkPolicyV1`；单解析固定 IP 代理拦截私网/元数据/loopback/DNS rebinding/CORS 预检/重定向，更新策略立即关闭违规隧道；Docker 实测 **CDP 断开时被拒本地 canary 收到 0 流量且 `file://` 被内核 `URLBlocklist` 拦截** |
| 12 | Quota, SPACE limits & command confinement | Tier 1 + Tier 2 + Tier 3 | 校验 3 MiB batch / 16 MiB file / 256 KiB argv / stdout 截断分类；Docker 实测 `prlimit` 限额；Firecracker（Tier 3）实测 `space-workloads.service.d` cgroup 聚合限额 |
| 13 | Pause / Suspend / Wake & token/policy recovery | Tier 1 + Tier 2 + Tier 3 | 生命周期读写门控防删除竞态；默认关闭自动空闲休眠/TTL；Docker 实测 `browserd` 重启后原令牌有效但自动恢复 `policy_version`；Firecracker（Tier 3）实测真实 `suspend`/`restore` |
| 14 | Write-ahead idempotency (3 crash points) & redacted replay | Tier 1 | 覆盖 `files:write_batch` 前提交 `Admitted->Dispatched`；同 `call_id` 异参 409；3 个故障点（提交前可续跑、提交后未发收口 `Indeterminate`、发后未存结果收口 `Indeterminate` 且计数=1）；禁用写动作 401/404 盲目重发改为提前续期；敏感负载不落盘（URL 仅留 `url_origin`）+ `redacted_on_replay: true`；TTL 只清加密负载 |
| 15 | SSE stream disconnect & output completeness | Tier 1 | SSE 断线后 `Last-Event-ID` 续传或 `GET /processes/{pid}` 恢复退出码，严格区分 `output_complete`、`resync_required`、`recovered_exit_only` 与主动截断 |
| 16 | Auth, Origin, Dual-mode Bridge & large response | Tier 1 + Tier 2 Docker 实证 | 未带 Bearer 返回 401、非法 MCP `Origin` 被拒；关闭 `port-sessions` 时免令牌 `agent-guest-ctl --op health` 探活、随机安全文件名请求、大响应走 `/run/agentui/resp/` 文件传输、孤儿文件清理与 Bridge 取消 |
| 17 | Dynamic page smart frame fence | Tier 1 + Tier 2 Docker 实证 | 真实 X11/Chromium 动图页面上，`smart` 模式点击稳定按钮不误报，按钮/窗口变化精准拦截 |
| 18 | Shortcuts, Unicode & Clipboard | Tier 1 + Tier 2 Docker 实证 | 真实 X11/Chromium 上 `Ctrl+a`/`Ctrl+c`/`Ctrl+v`/`Mod`、中文/Emoji 粘贴与恢复、剪贴板审计脱敏、取消后 `held_keys` 释放 |
| 19 | Settled & during-action Keyframe capture | Tier 1 + Tier 2 Docker 实证 | `post_action_settled` 实测稳定帧；`keyframes` 在动作前启动采帧，捕获真实拖拽过程关键帧 |
| 20 | Concurrency, Dual-tab handoff & real 3-UID / listener ownership | Tier 1 + Tier 2 Docker 实证 | `ui_mutex` 串行 + 双标签页 `Page.bringToFront` 跨工具交接；Docker 真实进程实证：`user` 无 sudo/不可写 `/opt/space-chromium`/不可连 `:99`、`9222`、`891-893`/重启窗口**无法抢占 `891-893`**；`agentbrowser` 不可读 `guest.token` 且不可连 `891`/`892` |

### 第二层：Docker Linux 真实桌面端到端验证（本机 macOS 可直接执行）

> [!IMPORTANT]
> **Cargo 虚拟 Workspace 测试发现规则**：`docker_e2e.rs` 归属在成员 crate `agent-execution/crates/gateway/tests/docker_e2e.rs`（而非虚拟 workspace 根的 `tests/`），通过 `-p agent-tool-gateway` 精确执行；需要防火墙的用例若容器缺少 `NET_ADMIN` 或 `nft` 规则加载失败，**直接报错失败、绝不静默跳过**。

```bash
# 构建真实 Linux 三 UID 桌面容器（user / agentbrowser / agentui + Xvfb + openbox + /opt/space-chromium + URLBlocklist + 受控出口代理 :893 + agent-browserd :891 + agent-computerd :892）
docker build -t space-agent-sandbox-dev -f agent-execution/docker/agent-sandbox-dev/Dockerfile agent-execution
# 运行真实端到端测试套件（容器带 --cap-add=NET_ADMIN 强制启用真实 nftables，显式放行测试用精确本地测试页 origin）
cd agent-execution
AGENT_E2E_DOCKER=1 AGENT_TEST_ALLOW_LOOPBACK_ORIGINS="http://127.0.0.1:18999" \
  cargo test -p agent-tool-gateway --test docker_e2e -- --ignored --nocapture
```

验证内容（覆盖第 2–13、16–20 项的真机进程实证）：
- 真实 `run_code`（`user` + 文件暂存源码 + `prlimit` 内存/进程限额，说明该结果仅证明容器进程限制，Firecracker cgroup 留给 Tier 3）；
- 真实 `run_browser`（双 `BrowserContext` 隔离、完整 actionability、受保护下载目录、`browserd` 重启后 `Target.getTargets` 与策略版本恢复）；
- **真实出口防绕过（第 11 项真机证据）**：受控代理阻断重定向/CORS 预检/私网/非白名单 loopback、策略更新立即关闭违规隧道，并在**断开 CDP 后**确认被拒 canary 端口收到 **0 连接 / 0 字节**且 `file://` 被内核 `URLBlocklist` 拦截；
- **真实三 UID / Xauthority / 监听归属与重启窗口（第 20 项真机证据）**：`user` 尝试 `sudo`、修改 `/opt/space-chromium`、连 `:99` / `9222` / `891-893`、在 daemon 重启窗口抢占 `bind(891/892/893)` 全部失败；`agentbrowser` 读 `/run/agentui/guest.token` 与连 `891`/`892` 全部失败；
- **真实 X11 画面/剪贴板/拖拽与双标签页三工具协同（第 16–20 项真机证据）**：动图页面 `smart` 围栏、中文/Emoji 粘贴、拖拽动作期 `keyframes`、Bridge 大响应与取消、`run_code` 启动 `http://127.0.0.1:18999` → `run_browser` 打开双标签页并切前台 → `run_computer` 截屏点击按钮 → `run_browser` 确认 DOM 状态变化。

### 第三层：真实 SPACE Linux + KVM 集群部署验证（需指定已授权的 Linux x86_64 + KVM 测试环境）

1. 按 [docs/installation.md](./docs/installation.md) 部署 SPACE Kind 或直连节点，先通过 `python3 examples/first_sandbox.py` 确认原生底座可用；
2. **通过 TAR Blob + SPACE 通用模板构建 API 发布 `agent-sandbox`**（注：`space-admin-cli template build` 仅接受 `seed` 和 `code-runtime`；Admin JSON 路由默认上限 2 MiB；`build-manager` gRPC 仅对内部 TLS 与授权身份 `space-builder-node-api` / 授权 operator 开放）：
   - 先获取 `agent-browser` 精确不可变摘要（`agent-browser@blake3:...` 或 `agent-browser@sha256:...`）；
   - 编译 3 个 Linux x86_64 二进制，运行 `publish_template pack` 打包为确定性 TAR；
   - 由具备内部 TLS 凭据的授权 operator/CI 经 `build-manager` `UploadBlob` 上传 TAR 至目标 builder 节点获取 `blob_sha256`；
   - 运行 `publish_template submit` 将 [agent-sandbox.toml](./templates/firecracker/recipes/agent-sandbox.toml) 转为 `TemplateBuildRequest` JSON（3 个 `copy` 步骤填写 `blob_sha256` + `source_path`，锁定 `agent-browser@<digest>`），调用 `POST /admin/api/v1/templates/agent-sandbox/builds` 并轮询 `GET /admin/api/v1/templates/agent-sandbox/builds/{job_id}` 直至 `succeeded`（显式传 `publish_tags: ["latest"]` 或直接配置 `SPACE_TEMPLATE=agent-sandbox@<content_hash>`）；
3. **新增部署 smoke 遵循 [AGENTS.md](./AGENTS.md#L102) 编写为 typed Python `space_smoke` 场景**，在真实 Firecracker VM 中实证：`agent-sandbox-init.service` 先于 `spaced` 与 5 个应用完成、`space-workloads.service.d` cgroup 聚合限额、真实 `suspend`/`restore` 恢复与冷/热启动延迟基线。

---

## 附录：核心技术名词解释

| 名词 | 英文全称 / 来源 | 通俗解释与在本系统中的作用 |
|---|---|---|
| **CDP** | Chrome DevTools Protocol | Chromium 浏览器内置的底层调试与自动化协议（基于 WebSocket + JSON-RPC），用于控制标签页导航、点击、输入、截屏、读取 DOM/无障碍树和导出 Cookie。本方案将 CDP 锁在 VM 内部 `127.0.0.1:9222`，仅由 `agent-browserd` 调用。 |
| **openbox** | Openbox Window Manager | 极轻量的 Linux X11 窗口管理器（内存占用仅几 MB），负责管理桌面窗口的边框、层级、聚焦与最大化。无它时 Chromium 等 GUI 应用可能无法正常切换焦点或处理弹出窗口。 |
| **Xvfb** | X Virtual Framebuffer | “虚拟内存显存”的 X11 显示服务器。无需物理显示器或 GPU，就能在 Linux 虚拟机里虚拟出一块 1440×900 的屏幕（`DISPLAY=:99`），让 Chromium 和桌面程序在其中正常渲染画面。 |
| **X11 / XTest / x11rb** | X Window System / XTest Extension / Rust X11 bindings | Linux 传统图形界面协议；`XTest` 是 X11 官方提供的“模拟真实鼠标和键盘事件”扩展；`x11rb` 是纯 Rust 实现的 X11 协议客户端库，用于直接截屏和发送键鼠事件，无需调用外部命令行工具。 |
| **XAUTHORITY** | X11 Magic Cookie Authorization | X11 的访问凭据文件。冷启动由 `agent-sandbox-init.service` 生成于 `/run/agentbrowser/Xauthority`（`0640 agentbrowser:agentui`），只允许浏览器用户与桌面控制守护进程连接屏幕 `:99`，防止 `run_code`（`user`）窥屏或篡改剪贴板。 |
| **Wayland / PipeWire / uinput** | 现代 Linux 图形与输入栈 | X11 的下一代替代架构（Wayland 合成器负责显示、PipeWire 负责抓屏、Linux 内核 `uinput` 负责虚拟键鼠设备）。本方案通过 `ComputerBackend` trait 预留了未来无痛迁移到 Wayland 的接口。 |
| **BrowserContext** | Playwright / CDP 浏览器上下文 | 单个 Chromium 进程内的轻量级“隐私隔离沙盒”，拥有独立的 Cookie、LocalStorage 和缓存（类似独立无痕窗口），创建成本远低于再开一个浏览器进程，用于隔离不同 Agent 会话。 |
| **AX Tree / Snapshot** | Accessibility Tree（无障碍树） | 浏览器为屏幕阅读器生成的语义化页面结构（按钮名称、输入框角色、链接文本等），比原始 HTML 精简 10 倍以上，非常适合 LLM 理解页面并定位元素。 |
| **Actionability / Auto-Wait** | 可操作性检查与自动等待 | 自动化点击/输入前的稳定性检查：自动等待元素渲染完成、可见、未被遮挡且位置稳定后再操作，大幅降低网页异步加载导致的点击失败。 |
| **Firecracker microVM** | AWS 开源轻量级微虚拟机 | SPACE 的底层硬件虚拟化隔离引擎，每个沙箱都是带独立 Linux 内核的微虚拟机（毫秒级启动），安全性远高于普通 Docker 容器。 |
| **cgroup / OOMScoreAdjust** | Linux Control Groups / OOM 优先级 | Linux 内核的资源限额机制；SPACE 的 `SetRuntime` 固定为 `OOMScoreAdjust=0`，因此本方案在 `run_code` 命令侧设独立 cgroup 内存/进程上限与 `OOMScoreAdjust=500`，使失控代码优先于桌面/浏览器守护进程被回收。 |
| **SPACE Control Plane / Data Plane** | 控制面 / 数据面 | 控制面（Management API + Postgres）管沙箱生命周期与鉴权；数据面（Data Plane）专门承载命令实时输出流（SSE）和端口代理流量，两者使用不同 Token 避免凭据混用。 |
| **SSE (`Last-Event-ID`)** | Server-Sent Events | 基于 HTTP 的单向实时事件推送协议，SPACE 用它流式回传命令的 `stdout`/`stderr` 和 `process_exited`；断线重连时带上 `Last-Event-ID` 可续传缓冲输出。 |
| **Port Session / DNAT / nftables** | 端口代理会话 / 目标地址转换 | SPACE 原生提供的安全端口通道：宿主机通过 Linux `nftables` 防火墙规则将流量 DNAT 转发进沙箱指定端口，外层由 Data Plane 用短期会话 Token 代理鉴权。 |
| **Command Bridge** | 命令桥接降级模式 | 当不开启端口代理时，Gateway 退回仅使用 SPACE `createCommand` 执行沙箱内轻量命令行工具 `agent-guest-ctl` 来调用本地 `127.0.0.1` 服务，保证兼容最严苛的集群环境。 |
| **Native Template Runtime (`schema_version = 2`)** | SPACE 原生模板启动声明 | SPACE 模板配方中声明开机常驻 systemd 服务（含健康检查探针和 `required` 策略）的标准格式，支持被 Base Snapshot（基础快照）与 Warm Pool（预热池）捕获，跳过浏览器冷启动。 |
| **Frame Fencing / ROI / `STALE_FRAME`** | 帧围栏 / 感兴趣区域 / 陈旧帧错误 | 防止 Agent “看着旧截图点错新页面”的机制：点击前检查活动窗口、目标坐标周围局部像素（ROI）及整屏布局是否已变，若变化则拒绝点击并返回可重试错误 `STALE_FRAME`。 |
| **MCP / `rmcp`** | Model Context Protocol / 官方 Rust MCP SDK | AI Agent 领域连接模型与外部工具的通用标准协议；`rmcp` 是其官方 Rust SDK，支持 `stdio`（本地管道）和 `Streamable HTTP` 两种传输方式。 |
| **Idempotency-Key** | 幂等键 | 写入/创建请求携带的唯一标识（本方案绑定 Agent `call_id`），网络超时重试时服务端识别相同 Key 返回原结果，防止命令或沙箱被重复创建/执行两次。 |
| **Artifact Store** | 内容寻址产物存储 | 将截图 PNG、下载文件、代码产出统一落盘并以 `art_*` ID + SHA-256 返回，避免把几 MB 的二进制或 Base64 直接塞进 LLM 上下文。 |
| **SSRF / RFC1918** | 服务端请求伪造 / 私有内网段 | 防止恶意网页或代码诱导沙箱访问云厂商元数据地址（`169.254.169.254`）或内网私网段（`10.0.0.0/8`、`172.16.0.0/12`、`192.168.0.0/16`）的安全防护机制。 |
