# 01　先让常驻的 space-agent 读图和查回执

[总览](../m1-agent-execution.md) · [下一篇 · 创建和连接 Session](02-session.md)

M1.0–M1.2 负责虚拟机里面的部分。方案 B 的 WebSocket 终止在数据面，Guest 进程不解析 WebSocket，也不接收用户的 attach token。所有命令从仓库根目录运行。每次只完成一个复选框，失败时先停在本步。

> **当前进度**　0.1、0.2 已有实现，0.3 的模型和 Cargo 登记也已存在。按当前工作区，下一步看 0.3.8。总览仍用旧示例路径和帧前缀，实际操作统一以本篇的 `spaced/guest/ui/model` 和 `frame_42_7` 为准。

## 0.1　跑通已经写好的回执测试

- [x] 打开 [Actions](../../agent-execution/crates/guest-ctl/src/service/actions.rs) 和 [测试文件](../../agent-execution/crates/guest-ctl/src/service/actions/tests.rs)。当前工作区已经实现 `lookup`。先运行以下命令，确认三个测试实际执行。

```sh
cargo test --manifest-path agent-execution/Cargo.toml --locked -p agent-guest-ctl --lib service::actions::tests
```

- [x] 读 `start → finish → lookup`，再读 `cancel`。给测试里的断言标注含义。`Unknown` 表示没有证据，`Running` 表示正在执行，`Finished` 返回需要进一步解析的回执，`Evicted` 表示内容被驱逐但 ID 仍被占用。查回执不能顺便取消动作。
- [x] 若得到 `running 0 tests`，检查 `actions.rs` 末尾的 `#[cfg(test)] mod tests;`、测试文件是否保存，以及过滤条件。迁移成功后改用 0.4 的主工作区命令。

## 0.2　复查 PNG 编码

- [x] [frame/tests.rs](../../agent-execution/crates/computerd/src/frame/tests.rs) 当前已有相同断言，无需重复粘贴。下面是参考写法。

```rust
#[test]
fn raw_png_respects_limit() {
    let snapshot = frame(false, false, 1);
    let raw = &snapshot.frame;
    let png = raw.encode_png(4 * 1024 * 1024).unwrap();
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert_eq!(raw.encode_png(png.len()).unwrap(), png);
    assert!(raw.encode_png(png.len() - 1).is_err());
}
```

- [x] 在 [RawFrame::encode](../../agent-execution/crates/computerd/src/frame.rs) 里找 `let mut png = Vec::new();`。把这里到长度检查结束的代码提取到 `pub fn encode_png(&self, limit: usize) -> Result<Vec<u8>, ToolError>`，末行写 `Ok(png)`。原处改成 `let png = self.encode_png(limit)?;`。新库只迁移原始编码和帧检查，不迁移旧 Base64 适配器。

```sh
cargo test --manifest-path agent-execution/Cargo.toml --locked -p agent-computerd --lib frame::tests
```

通过标准是新测试和已有的焦点、帧历史、屏幕变化测试都通过。这里不需要真实 X11。可以先停在这里，下一步开始迁移。

## 0.3　先建纯 Rust 模型

**本节目标**　在根工作区创建 `pplx-space-spaced-guest-ui-model`，先跑通 5 个测试，再让 Guest 协议引用它。今天只做四个类型，暂时用不到数据库、WebSocket 或虚拟机。

当前工作区已经有 [模型源码](../../crates/l20_domain/spaced/guest/ui/model/src/lib.rs) 和五个测试。先做 0.3.6 复查，再做 0.3.8 补空的 BUILD.bazel。0.3.1–0.3.5 供从零搭建时参考，不要覆盖已有实现。保留现有的 `ToolCallId` 命名，它对应总览中的 `CallId` 和线上字段 `call_id`。整个项目只需要一份类型定义。最终依赖方向如下。

```text
spaced/guest/protocol  ──► spaced/guest/ui/model ◄── 未来的 agent/ui/store
    线协议和转换              四个纯 Rust 类型          数据库读写
```

| 类型 | 举例 | 何时产生 |
| --- | --- | --- |
| `ToolCallId` | 一次逻辑点击的编号 | 首次预留时生成，断线重试沿用 |
| `ActionId` | 实际下发给 Guest 的编号 | 唯一一次派发时生成 |
| `DesktopGeneration` | `12` | 读取控制面保存的桌面代次，恢复后由控制面推进 |
| `FrameToken` | `frame_42_7` | Guest 的帧历史生成。42 是启动纪元，7 是序号，与桌面代次分开 |

### 0.3.1　先确认目录，再建空文件

- [ ] 在 SPACE 根目录执行。先检查有没有同名文件。已有内容的文件只补缺少的部分。以下命令不覆盖文件内容。

```sh
git rev-parse --show-toplevel
git status --short
rg -n 'pplx-space-spaced-guest-ui-model|spaced/guest/ui/model' Cargo.toml
mkdir -p crates/l20_domain/spaced/guest/ui/model/src
touch crates/l20_domain/spaced/guest/ui/model/{Cargo.toml,BUILD.bazel}
touch crates/l20_domain/spaced/guest/ui/model/src/{lib.rs,frame.rs,tests.rs}
```

第一次搜索没有输出很正常。这里用 Bash 或 Zsh。下文的 `model/` 都指 `crates/l20_domain/spaced/guest/ui/model/`。以当前 model 源码为准。

### 0.3.2　填写两个 Cargo.toml

- [ ] 打开 [根 Cargo.toml](../../Cargo.toml)，搜索 `"crates/l20_domain/node/model",`，在它上面插入一行。它属于 `[workspace]` 的 `members` 数组。

```toml
    "crates/l20_domain/spaced/guest/ui/model",
```

- [ ] 仍在根文件中搜索 `pplx-space-node-model = `，在它上面插入下一行，属于 `[workspace.dependencies]`。第一处让 Cargo 找到新包，第二处让其他包可以用 `workspace = true` 引用它。

```toml
pplx-space-spaced-guest-ui-model = { path = "crates/l20_domain/spaced/guest/ui/model" }
```

- [ ] 把下面的完整内容写入新建的 `model/Cargo.toml`。写法参考 [node/model](../../crates/l20_domain/node/model/Cargo.toml)。`uuid` 需要主动开启 `v7` 和 `serde`。`thiserror` 给已有帧解析错误使用。`serde_json` 只供测试。

```toml
[package]
name = "pplx-space-spaced-guest-ui-model"
version.workspace = true
edition.workspace = true
rust-version.workspace = true
authors.workspace = true
license.workspace = true
publish.workspace = true

[lints]
workspace = true

[dependencies]
serde = { workspace = true, features = ["derive"] }
thiserror = { workspace = true }
uuid = { workspace = true, features = ["serde", "v7"] }

[dev-dependencies]
serde_json = { workspace = true }
```

### 0.3.3　写入 model/src/lib.rs

- [ ] 将下面代码放进 `lib.rs`。两个 ID 虽然都包着 UUID，Rust 仍能阻止你把 `ToolCallId` 传给要求 `ActionId` 的函数。`serde(transparent)` 让 JSON 保持单个值。`generate()` 只负责产生新编号，读取已有编号不能重新生成。

```rust
use serde::{Deserialize, Serialize};
use uuid::Uuid;

mod frame;
pub use frame::{FrameToken, InvalidFrameToken};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ToolCallId(Uuid);

impl ToolCallId {
    pub fn generate() -> Self {
        Self(Uuid::now_v7())
    }

    pub fn as_uuid(self) -> Uuid {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ActionId(Uuid);

impl ActionId {
    pub fn generate() -> Self {
        Self(Uuid::now_v7())
    }

    pub fn as_uuid(self) -> Uuid {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DesktopGeneration(u64);

impl DesktopGeneration {
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

#[cfg(test)]
mod tests;
```

这里的 `mod frame;` 会加载旁边的 `frame.rs`，`pub use` 允许使用者直接导入 `pplx_space_spaced_guest_ui_model::FrameToken`。`#[cfg(test)]` 让 `tests.rs` 只参与测试构建。下一步补完帧类型再编译。

### 0.3.4　把旧帧解析代码搬进 model/src/frame.rs

- [ ] 先在 `frame.rs` 顶部写这两条导入。

```rust
use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};
```

- [ ] 打开 [原 computer.rs](../../agent-execution/crates/protocol/src/computer.rs#L8)。从 `pub struct FrameToken` 上方的 `#[derive(...)]` 开始，一直复制到 `pub struct InvalidFrameToken;` 这一行，粘到导入语句下面。当前对应第 8–60 行。用下面命令可以预览这段代码。

```sh
sed -n '8,60p' agent-execution/crates/protocol/src/computer.rs
```

- [ ] 对照检查文件包含 `FrameToken`、`Display`、`FromStr`、`TryFrom<String>`、`From<FrameToken> for String` 和 `InvalidFrameToken`。旧代码使用 `frm_`，新模型对 Display、strip_prefix、错误提示及测试统一使用 `frame_`。到这里就停，后面的 `impl JsonSchema` 和 `RunComputerInput` 不属于本次练习。

你的草稿中 `#[serde(try_from = "String", into = "String")]` 告诉 serde 在 JSON 字符串和帧之间做转换。只复制结构体会缺少这两个转换实现。复用已有解析逻辑还会保留对错误前缀、前导零和数字溢出的检查。

### 0.3.5　写入 model/src/tests.rs

- [ ] 下面是完整的测试文件。所谓往返，就是将一个 Rust 值编码成 JSON，再解码回来并比较是否相等。

```rust
use super::*;

#[test]
fn call_id_round_trip() {
    let id = ToolCallId::generate();
    assert_eq!(id.as_uuid().get_version_num(), 7);
    let json = serde_json::to_string(&id).unwrap();
    assert_eq!(serde_json::from_str::<ToolCallId>(&json).unwrap(), id);
}

#[test]
fn action_id_round_trip() {
    let id = ActionId::generate();
    assert_eq!(id.as_uuid().get_version_num(), 7);
    let json = serde_json::to_string(&id).unwrap();
    assert_eq!(serde_json::from_str::<ActionId>(&json).unwrap(), id);
}

#[test]
fn generation_is_a_number() {
    let generation = DesktopGeneration::new(12);
    assert_eq!(serde_json::to_string(&generation).unwrap(), "12");
    let back: DesktopGeneration = serde_json::from_str("12").unwrap();
    assert_eq!(back.get(), 12);
    assert!(serde_json::from_str::<DesktopGeneration>("-1").is_err());
}

#[test]
fn frame_round_trip() {
    let frame = FrameToken { boot_epoch: 42, seq: 7 };
    let json = serde_json::to_string(&frame).unwrap();
    assert_eq!(json, r#""frame_42_7""#);
    assert_eq!(serde_json::from_str::<FrameToken>(&json).unwrap(), frame);
}

#[test]
fn frame_rejects_bad_input() {
    for bad in ["42_7", "frame_042_7", "frame_1_", "frame_1_2_3"] {
        assert!(bad.parse::<FrameToken>().is_err(), "{bad}");
    }
}
```

### 0.3.6　第一次编译，只跑新包

- [ ] 回到根目录执行。新增 workspace 成员会更新根 `Cargo.lock`，第一条允许 Cargo 写入。你已经有本地锁文件改动，请对照差异，不要删除或重建整份锁文件。

```sh
cargo check -p pplx-space-spaced-guest-ui-model
git diff -- Cargo.toml Cargo.lock
cargo fmt -p pplx-space-spaced-guest-ui-model
cargo test --locked -p pplx-space-spaced-guest-ui-model --lib
```

看到 `5 passed; 0 failed` 就可以先停下来。想亲手验证类型隔离，可以临时在 `call_id_round_trip` 中插入 `let _: ActionId = id;`。预期得到 `E0308`，删掉这一行再运行一次。

### 0.3.7　把 protocol 改成引用新包

- [ ] 打开 [Guest 协议的 Cargo.toml](../../crates/l20_domain/spaced/guest/protocol/Cargo.toml)，在已有的 `[dependencies]` 下加一行。依赖方向遵循 [领域层约定](../../crates/l20_domain/AGENTS.md)。

```toml
pplx-space-spaced-guest-ui-model = { workspace = true }
```

- [ ] 当前 protocol 已登记依赖。实际用到时在转换模块写 `use pplx_space_spaced_guest_ui_model::{ActionId, DesktopGeneration, FrameToken, ToolCallId};`。只引入所用类型，无需新建 agent.rs 或复制定义。

- [ ] protocol 增加了依赖边，允许 Cargo 再更新一次锁文件，再跑两个包的测试。

```sh
cargo check -p pplx-space-spaced-guest-protocol
cargo test --locked -p pplx-space-spaced-guest-ui-model -p pplx-space-spaced-guest-protocol
cargo tree --locked -p pplx-space-spaced-guest-ui-model --depth 1
```

检查输出。model 的直接依赖中不应出现 Guest protocol、tonic、X11 或 SQL 驱动。反向引用会形成循环。

### 0.3.8　补齐 Bazel 的两个构建目标

- [ ] 打开 [node/model/BUILD.bazel](../../crates/l20_domain/node/model/BUILD.bazel) 与 [公共 API 构建文件](../../crates/l20_domain/public/api/BUILD.bazel)。以下版本标签取自当前仓库的 Bazel 文件。根 Cargo 锁文件中的版本可能不同，先核对 Bazel 解析结果和特性，尤其是 uuid 的 `serde` 与 `v7`。按 [Bazel 约定](../../bazel/AGENTS.md) 同步依赖。

```sh
bazel query '@crates//:*' | grep -E ':(uuid|serde|serde_json|thiserror)-[0-9]'
```

- [ ] 将以下内容放到 `model/BUILD.bazel`。版本标签如有不同，使用上一步实际解析到的标签。只有测试目标包含 `tests.rs` 和 `serde_json`。

```starlark
load("//bazel:rust.bzl", "space_rust_library", "space_rust_test")

space_rust_library(
    name = "lib",
    srcs = ["src/frame.rs", "src/lib.rs"],
    crate_name = "pplx_space_spaced_guest_ui_model",
    crate_root = "src/lib.rs",
    edition = "2024",
    visibility = ["//visibility:public"],
    deps = [
        "@crates//:serde-1.0.229",
        "@crates//:thiserror-2.0.20",
        "@crates//:uuid-1.26.1",
    ],
)

space_rust_test(
    name = "unit_test",
    srcs = ["src/frame.rs", "src/lib.rs", "src/tests.rs"],
    crate_name = "pplx_space_spaced_guest_ui_model",
    crate_root = "src/lib.rs",
    edition = "2024",
    deps = [
        "@crates//:serde-1.0.229",
        "@crates//:serde_json-1.0.157",
        "@crates//:thiserror-2.0.20",
        "@crates//:uuid-1.26.1",
    ],
)
```

- [ ] 打开 [Guest 协议的 BUILD.bazel](../../crates/l20_domain/spaced/guest/protocol/BUILD.bazel)。在 `lib` 和 `unit_test` 两个目标中分别补下面两项。逐行加到对应列表或字典中，保留原条目。无需修改 `build_script`。

```starlark
# aliases
"//crates/l20_domain/spaced/guest/ui/model:lib": "pplx_space_spaced_guest_ui_model",
# deps
"//crates/l20_domain/spaced/guest/ui/model:lib",
```

```sh
bazel test //crates/l20_domain/spaced/guest/ui/model:unit_test //crates/l20_domain/spaced/guest/protocol:unit_test
cargo arch
git status --short --untracked-files=all
```

### 0.3.9　对照常见报错

| 现象 | 第一处检查 |
| --- | --- |
| `package ID specification ... did not match` | 根 `members` 是否加了路径，终端是否还在旧子工作区 |
| `no function ... now_v7` 或 UUID 不能序列化 | 新包 `uuid` 的 `v7`、`serde` 两个 feature 是否都在 |
| `FrameToken: TryFrom<String>` 未满足 | 0.3.4 是否只复制了结构体，遗漏转换实现 |
| `unresolved import serde` 出现在旧协议包 | 检查协议转换模块是否重复定义类型，优先引用模型的公开类型 |
| Cargo 通过但 Bazel 找不到模块 | 检查两个目标的 `srcs`、`deps` 和 `aliases`，再核对外部依赖版本 |
| `bazel: command not found` | 先保留 Cargo 测试结果，Bazel 验收标为待验证 |

**完成标准**　四个类型各自只有一个正式定义，五个模型测试通过，protocol 能导入它们，分层与 Bazel 检查通过。下一步再迁移 `ComputerAction`、`BrowserAction` 和输入限额，按 [03 的 4.2](03-api-store.md) 添加写调用状态机。

## 0.4　合并两个原有引擎

### 0.4.1　先让新 crate 能编译

1. 打开 [guest/execution](../../crates/l40_api/spaced/guest/execution/Cargo.toml) 看包头，沿用 0.3.2 的 workspace 继承写法。下面只建目录。尚未实现的文件都是建议路径。
2. 在两个目录各建 `Cargo.toml` 和 `BUILD.bazel`。服务库包名用 `pplx-space-spaced-guest-agent`，应用包名用 `pplx-space-spaced-guest-agent-svc`。应用清单的 `[[bin]]` 设置 `name = "space-agent"` 和 `path = "src/main.rs"`。
3. 根清单登记两个 member 和库的 workspace dependency。服务库依赖模型，应用依赖服务库。先用空的 `lib.rs` 和 `fn main() {}` 验证路径，随后替换入口。

```sh
mkdir -p crates/l40_api/spaced/guest/agent/src/{computer,browser}
mkdir -p crates/l50_app/spaced/guest/agent/svc/src
cargo check -p pplx-space-spaced-guest-agent -p pplx-space-spaced-guest-agent-svc
```

### 0.4.2　按模块搬，每次只编一个

| 次序 | 源文件和目标 | 验收 |
| --- | --- | --- |
| 1 | 先复制 [动作表](../../agent-execution/crates/guest-ctl/src/service/actions.rs) 和子模块 tests 到新库 `src/actions.rs`、`src/actions/tests.rs`。在 lib.rs 加 `mod actions;` | 用类型化结果取代旧 axum 包装，0.1 的三个断言仍成立 |
| 2 | [帧代码](../../agent-execution/crates/computerd/src/frame.rs) 放入 `src/computer/frame.rs`。在 lib.rs 加 `mod computer;`，在 `computer/mod.rs` 加 `mod frame;` | 将 FrameToken 的导入改成新 model，先编过 0.2 测试 |
| 3 | 逐个接 capture、backend、x11，再搬 [CDP](../../agent-execution/crates/browserd/src/cdp/) | 每次先解决第一条编译错误，避免同时移动整个目录树 |
| 4 | 最后接 [出口代理](../../agent-execution/crates/browserd/src/egress_proxy.rs) 和启动函数 | 两个引擎使用同一个服务状态，重复连接不更改 boot_id |

先搜旧导入。纯类型缺失就补到模型，I/O 代码留在服务库。不要让根工作区反向引用旧 Gateway。

```sh
rg -n 'agent_sandbox_protocol|agent_guest_ctl|axum|guest.token' crates/l40_api/spaced/guest/agent/src
cargo test --locked -p pplx-space-spaced-guest-agent --lib
```

#### 0.4.2.1　把回执从 HTTP 响应改成 Rust 枚举

先看一次成功点击。旧代码把结果序列化成 JSON 字节，连同 HTTP 状态码一起缓存，调用者用 `receipt.response()` 构造 axum 响应。新链路只需要记录**哪个进程、哪个动作、结果是什么**。查询时拿到 `Arc<StoredReceipt>`，直接匹配 `receipt.outcome`。以后由 gRPC 适配器转成 protobuf，数据面负责 WebSocket 帧。PNG 另走观察流。

本节只改新库 [actions.rs](../../crates/l40_api/spaced/guest/agent/src/actions.rs) 和 [actions/tests.rs](../../crates/l40_api/spaced/guest/agent/src/actions/tests.rs)。保留旧工作区的 HTTP 代码供对照。本次先沿用注册表已有的 `Uuid` 参数，后续接入时再统一使用模型的 `ActionId`。

**第一步　替换文件头**

在新库的 `src/actions.rs` 搜索 `pub type CompletionRx`。保留这一行及之后的代码。把文件开头到这一行之前的所有内容替换为下面的代码。旧的 `status()`、`failed<T>()`、`response()` 和 JSON 序列化都会一起移除。

```rust
use std::{collections::{HashMap, VecDeque}, sync::Arc};
use jiff::Timestamp;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const MAX_IDS: usize = 4096;
const MAX_RECEIPTS: usize = 1024;
const MAX_ID_AGE_MS: i64 = 10 * 60 * 1000;
const MAX_FUTURE_SKEW_MS: i64 = 60 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureCode {
    InvalidInput,
    StaleFrame,
    PolicyDenied,
    GuestError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Succeeded,
    Failed(FailureCode),
    Cancelled,
    OutcomeUnknown,
    NotFound,
}

#[derive(Debug)]
pub struct StoredReceipt {
    pub boot_id: Uuid,
    pub action_id: Uuid,
    pub outcome: Outcome,
}

impl StoredReceipt {
    pub fn new(boot_id: Uuid, action_id: Uuid, outcome: Outcome) -> Arc<Self> {
        Arc::new(Self { boot_id, action_id, outcome })
    }
}
```

这里用 `Failed(FailureCode)` 表示执行器能确定的失败。`OutcomeUnknown` 表示可能已经点击但无法证实结果。`NotFound` 只用于兼容现有取消分支，不能据此确认没执行过。`FailureCode` 是起步集合，迁移引擎时按需补齐。不要把未知错误一律归为可再次执行的失败。

**第二步　修改 Actions 和 finish**

1. 在 `pub struct Actions` 里只删除 `cached_bytes: usize,`。保留 `finished`、`order`、`unconfirmed` 和时钟字段。
2. 在 `finish` 中把 `if receipt.uncertain {` 替换为 `if receipt.outcome == Outcome::OutcomeUnknown {`。保留下面保存 `self.unconfirmed`、`self.remember` 和通知等待者的逻辑。这样不再需要单独维护一个可能与枚举矛盾的布尔值。
3. 调用方现在这样构造回执。这里只展示函数内的一行，不要粘到文件顶层。

```rust
let receipt = StoredReceipt::new(boot, id, Outcome::Succeeded);
```

失败时第三个参数可以写成 `Outcome::Failed(FailureCode::StaleFrame)`。调用方只在 `Admission::Started` 分支进入真实执行器。`Admission::Finished(receipt)` 分支读取已存结果，绝不能再点一次。

**第三步　修改 cancel 的两处构造**

在 `pub fn cancel` 中做以下替换，其他逻辑保持原样。

- 在 `if !self.fresh(id)?` 分支，将第三个参数 `ActionOutcome::<()>::NotFound` 换成 `Outcome::NotFound`。
- 在函数末尾，将包含 `failed::<()>` 的整个 `let receipt = ...;` 替换为下面一行。保留紧随其后的 `self.remember(id, receipt.clone());`，这样先到的取消仍能挡住迟到的点击。

```rust
let receipt = StoredReceipt::new(self.boot_id, id, Outcome::Cancelled);
```

正在执行时仍返回 `Cancellation::Wait`。只能在执行器确认已停止且能够确定结果后报告取消成功。

**第四步　将字节缓存改成条数限制**

固定字段的回执不再有 `body.len()`。此处建议最多保存 1024 条完整回执，仍保留 4096 个去重 ID。1024 是示例预算，可根据实测调整。将整个 `fn remember` 替换为以下方法。

```rust
    fn remember(&mut self, id: Uuid, receipt: Arc<StoredReceipt>) {
        while self.order.len() >= MAX_RECEIPTS {
            let oldest = self.order.pop_front().expect("nonempty receipt queue");
            if let Some(slot) = self.finished.get_mut(&oldest) {
                *slot = None;
            }
        }
        self.order.push_back(id);
        self.finished.insert(id, Some(receipt));
    }
```

注意 `*slot = None` 只移除回执内容。若改成 `remove`，迟来的同一动作可能被当成新动作。`unconfirmed` 独立保留。接着在 `fn advance` 中，只替换从 `self.finished.retain(` 到它对应的 `});` 这一段。保留前面的水位计算和后面的 `self.order.retain(...)`。

```rust
self.finished.retain(|id, _| id_millis(*id) >= cutoff);
```

**第五步　调整原测试并补两条回归测试**

打开新库的 `src/actions/tests.rs`。删除 `use agent_sandbox_protocol::guest::ActionOutcome;`。保留 `use super::*;`。把第一条测试中的 `ActionOutcome::Succeeded { response: () }` 换成 `Outcome::Succeeded`。其他断言不动。然后在文件末尾追加以下测试。

```rust
#[test]
fn unknown_outcome_blocks_next_action() {
    let boot = Uuid::now_v7();
    let mut actions = Actions::new(boot);
    let id = Uuid::now_v7();
    let shutdown = CancellationToken::new();
    assert!(matches!(actions.start(id, &shutdown), Ok(Admission::Started(..))));
    actions.finish(id, StoredReceipt::new(boot, id, Outcome::OutcomeUnknown));
    assert!(matches!(actions.start(Uuid::now_v7(), &shutdown),
        Err(RegistryError::Unconfirmed)));
}

#[test]
fn eviction_keeps_the_id_reserved() {
    let mut actions = Actions::new(Uuid::now_v7());
    let first = Uuid::now_v7();
    assert!(actions.cancel(first).is_ok());
    for _ in 0..MAX_RECEIPTS {
        assert!(actions.cancel(Uuid::now_v7()).is_ok());
    }
    assert!(matches!(actions.lookup(first), ReceiptLookup::Evicted));
    assert!(matches!(actions.start(first, &CancellationToken::new()),
        Err(RegistryError::Expired)));
}
```

**第六步　编译与排错**

在新库 [Cargo.toml](../../crates/l40_api/spaced/guest/agent/Cargo.toml) 确认 `uuid` 开启 `v7`，`tokio` 开启 `sync`。替换已有同名依赖行，不要重复声明。其余模块可能仍需要 serde，先不要从整个包删除。

```toml
uuid = { workspace = true, features = ["v7"] }
tokio = { workspace = true, features = ["sync"] }
```

从根目录运行以下命令。第一条在这两个文件里应当没有命中。

```sh
rg -n 'axum|agent_sandbox_protocol|cached_bytes|receipt\.body|receipt\.uncertain|ActionOutcome|StatusCode' crates/l40_api/spaced/guest/agent/src/actions{.rs,/tests.rs}
cargo test --locked -p pplx-space-spaced-guest-agent --lib actions::tests
```

Cargo 的过滤参数只筛选运行的测试，仍会编译整个库。当前 [computer/frame.rs](../../crates/l40_api/spaced/guest/agent/src/computer/frame.rs) 还在引用旧协议。如果它阻塞编译，可以用下列命令将两个文件复制到临时目录独立验证，不用注释 `mod computer;`。

```sh
demo=$(mktemp -d)
mkdir -p "$demo/src/actions"
cp crates/l40_api/spaced/guest/agent/src/actions.rs "$demo/src/"
cp crates/l40_api/spaced/guest/agent/src/actions/tests.rs "$demo/src/actions/"
printf '%s\n' 'pub mod actions;' > "$demo/src/lib.rs"
cat > "$demo/Cargo.toml" <<'EOF'
[package]
name = "receipt-demo"
version = "0.1.0"
edition = "2024"
[dependencies]
uuid = { version = "1", features = ["v7"] }
jiff = "0.2"
tokio = { version = "1", features = ["sync"] }
tokio-util = { version = "0.7", features = ["rt"] }
EOF
cargo test --manifest-path "$demo/Cargo.toml" --lib
```

预期 `5 passed; 0 failed`。独立测试只证明注册表行为。等帧模块迁移好后再跑完整新库。下一步接 gRPC 时把结果枚举逐项映射成协议字段，不要用 `format!("{:?}", ...)` 作为协议值。

### 0.4.3　完成后逐项确认

- [ ] 按总览建 `crates/l40_api/spaced/guest/agent`。先迁入 `actions.rs` 与测试。将旧 `StoredReceipt` 的 HTTP body 替换为有界的结果枚举，保留失败码、未知及取消状态。把 0.1 的测试放到新 crate 再跑一遍。
- [ ] 依次迁入 `computer/{frame,capture,x11,backend}`、`browser/{cdp,backend}` 与 `egress_proxy`。每搬一组就改导入并单测。把 0.2 的测试放在新 `computer/frame/tests.rs`。保留未对外开放的引擎能力，暂不暴露新动作。
- [ ] 只构造一个服务状态，包含一次生成的 `boot_id`、一张 `Actions` 表、一个异步桌面锁、两个引擎和策略状态。禁止每条连接重新创建。应用入口 `crates/l50_app/spaced/guest/agent/svc` 只负责启动和关闭。

```sh
cargo test --locked -p pplx-space-spaced-guest-agent
cargo arch
```

- [ ] 最后迁移模板脚本、打包工具与 Docker 夹具。核对旧源码使用方、未提交测试和回滚依赖后再清理。删除前先保留可复现的迁移测试，后续教程都在根 workspace 操作。

## 1.1　验证普通 Guest 默认没有 UI

### 1.1.1　先对照生成输入

```sh
rg -n 'GUEST_OPERATION_(GUEST_CONFIG|OBSERVE|ACTION)' proto/spaced/platform/v1/platform.proto
cargo test --locked -p pplx-space-spaced-guest-protocol --lib platform::tests
```

1. 应看到三个不同编号。保留已有值，不能重排。
2. 打开 [平台模型](../../crates/l20_domain/spaced/guest/protocol/src/platform.rs)，依次搜索 `linux`、`wire` 和 `supports`。前者给出默认值，后两者用于构造测试输入和断言。
3. 在原测试文件末尾加入下一段，直接复用文件已有的 `use super::*;`。测试通过只说明显式声明可解析。镜像和连接授权留到 2.2。

- [ ] [platform.proto](../../proto/spaced/platform/v1/platform.proto) 的 9 已属于 GuestConfig。当前草稿已有 Observe 10 和 Action 11，避免再次添加。在 [平台测试](../../crates/l20_domain/spaced/guest/protocol/src/platform/tests.rs) 追加下面的单测。

```rust
#[test]
fn ui_is_opt_in() {
    let linux = GuestPlatform::linux();
    assert!(!linux.supports(GuestOperation::Observe));
    assert!(!linux.supports(GuestOperation::Action));
    let mut wire = linux.wire();
    wire.operations.push(GuestOperation::Observe as i32);
    let peer = GuestPlatform::parse(wire, GuestOs::Linux).unwrap();
    assert!(peer.supports(GuestOperation::Observe));
    assert!(!peer.supports(GuestOperation::Action));
}
```

```sh
cargo test --locked -p pplx-space-spaced-guest-protocol --lib ui_is_opt_in
```

## 1.2　用 Proto 描述一张图

### 1.2.1　创建消息文件

在 [operations.proto](../../proto/spaced/operations/v1/operations.proto) 旁创建 `agent_ui.proto`，首版写入如下内容。`oneof` 在 Rust 中会生成可选枚举，收到空值要显式报错。

```proto
syntax = "proto3";
package space.spaced.operations.v1;

enum UiSource {
  UI_SOURCE_UNSPECIFIED = 0;
  UI_SOURCE_COMPUTER = 1;
  UI_SOURCE_BROWSER = 2;
}
message ObserveUiRequest {
  UiSource source = 1;
  uint32 max_bytes = 2;
  uint64 desktop_generation = 3;
}
message UiFrameHeader {
  string frame_id = 1;
  uint32 width = 2;
  uint32 height = 3;
  uint32 total_bytes = 4;
  bytes sha256 = 5;
  uint64 desktop_generation = 6;
}
message UiFrameChunk {
  uint32 offset = 1;
  bytes data = 2;
}
message ObserveUiPart {
  oneof part {
    UiFrameHeader header = 1;
    UiFrameChunk chunk = 2;
  }
}
```

### 1.2.2　修改生成器

1. 在 build.rs 搜 `let operations_proto`，下方加 `let ui_proto = proto_root.join("spaced/operations/v1/agent_ui.proto");`。
2. 用 `&[operations_proto, ui_proto]` 替换 `std::slice::from_ref(&operations_proto)`。同包只调用一次编译器。
3. 在原 `FileChunk.data` 映射后串接 `.bytes(".space.spaced.operations.v1.UiFrameChunk.data")`。检查原文件块仍生成 Bytes。
4. 运行以下检查。若 `cargo check` 成功而 Bazel 报找不到 import，先核对 proto 目标的 srcs 和 deps。

```sh
protoc -I proto --descriptor_set_out=/dev/null proto/spaced/operations/v1/agent_ui.proto
cargo check --locked -p pplx-space-spaced-guest-protocol
```

### 1.2.3　写一个能独立测试的块校验函数

把下面的起步函数放在 `ui_frame.rs`，从协议库 lib.rs 声明模块。由调用方维护总长和已收字节数，只有 `Some` 才推进。另测流结束时是否恰好收完。

```rust
pub fn advance(received: u32, total: u32, offset: u32, len: usize) -> Option<u32> {
    if offset != received || !(1..=65536).contains(&len) {
        return None;
    }
    received.checked_add(u32::try_from(len).ok()?).filter(|&end| end <= total)
}

#[test]
fn contiguous_chunks() {
    assert_eq!(advance(0, 5, 0, 3), Some(3));
    assert_eq!(advance(3, 5, 3, 2), Some(5));
    assert_eq!(advance(3, 5, 2, 2), None);
    assert_eq!(advance(3, 5, 3, 3), None);
}
```

### 1.2.4　逐项检查

- [ ] 拟建 `proto/spaced/operations/v1/agent_ui.proto`。包名跟 [operations.proto](../../proto/spaced/operations/v1/operations.proto) 一致。定义来源枚举、请求、帧头、数据块和 `oneof` 响应。帧头带尺寸、frame_id、桌面代次、总长和摘要。块带 `offset` 和 `bytes data`。
- [ ] 在 [build.rs](../../crates/l20_domain/spaced/guest/protocol/build.rs) 搜 `operations_proto`，把新文件和原 operations 文件放在同一次生成调用里。为块数据加 `Bytes` 映射和敏感字段 Debug 限制。在 [proto/BUILD.bazel](../../proto/BUILD.bazel) 更新 `spaced_operations_v1_proto` 及引用目标。
- [ ] 在协议 crate 新建 `ui_frame.rs`。用一个 `received: u32` 记录已收字节。每块要求 `offset == received`，用 `checked_add` 更新。测试总长 5 时 `(0,3),(3,2)` 成功，重复、缺块、越界、错误摘要、无头或空块失败。

## 1.3　先生成一个 RPC

### 1.3.1　只接观察

1. 在下文两个文件的 import 区加入 `import "spaced/operations/v1/agent_ui.proto";`。各自保留原 package。
2. 文件末尾各新增以下服务。先生成 ObserveUi，再添加状态方法。

```proto
service AgentUi {
  rpc ObserveUi(space.spaced.operations.v1.ObserveUiRequest)
    returns (stream space.spaced.operations.v1.ObserveUiPart);
}
```

3. 编译后搜索生成的 `trait AgentUi`，只读生成文件。从 trait 复制签名和 `ObserveUiStream` 约束到服务实现。流元素应为 `Result<ObserveUiPart, tonic::Status>`。
4. 在消息文件新增 `GetUiStatusRequest` 与 `GetUiStatusResponse`，响应包含 boot、桌面代次、策略版本和就绪标志。再给两个服务新增同名 unary RPC，核对旧客户端仍能编译。

```sh
cargo check --locked -p pplx-space-spaced-guest-protocol -p pplx-space-spaced-protocol
rg --no-ignore 'trait AgentUi' target/debug/build -g '*.rs'
```

- [ ] 在 [Guest](../../proto/spaced/bridge/guest/v1/guest.proto) 与 [Host](../../proto/spaced/host/v1/host.proto) 协议增加 `AgentUi` 服务，先加 `ObserveUi` 服务端流与 `GetUiStatus`。参照 `Read` 的全限定类型名。后续四个 RPC 按总览 M1.1 增补。不要修改文件 worker 的私有协议。
- [ ] 依次编译、补全 trait 与模拟服务。`E0046` 指向缺少的方法或流关联类型。未启用的分支先明确拒绝。

```sh
cargo check --locked -p pplx-space-spaced-guest-protocol -p pplx-space-spaced-protocol
cargo test --locked -p pplx-space-spaced-guest-protocol -p pplx-space-spaced-protocol
```

## 2.1　用临时 socket 测一次抓图

### 2.1.1　把真实屏幕替换成一张固定图片

1. 在服务库 `src/server/tests.rs` 复用 0.2 合成帧。用临时目录持有 socket 路径，目录对象活到测试结束。
2. 先绑定 `tokio::net::UnixListener` 再启动服务任务，避免依赖启动延时。客户端以 `UnixStream` 连接，测试配置注入当前 UID。正式服务仍严格核验身份。
3. 调用一次 ObserveUi，第一项必须是 header，随后每块调用 `advance`。结束时断言总长、摘要和原始 PNG 完全相同。
4. 再造一张超过三块的图片，只取第一块就 drop 客户端流。用 `tokio::time::timeout` 等待生产任务结束，确认下一次请求成功。测试退出时停服并等待任务结束。

```sh
cargo test --locked -p pplx-space-spaced-guest-agent --lib server::tests
```

若运行 0 个测试，检查 `lib.rs → server.rs → server/tests.rs` 的模块声明。

- [ ] 在新库 `src/server.rs` 先注入静态图片，临时 UDS 上用 tonic 客户端获取一帧。每块最多 64 KiB，队列最多两块。拿到有界图片后释放桌面锁。中途停止读取，断言上游停止和许可释放。
- [ ] 正式版本只监听 `/run/agentui/agent-ui.sock`，受保护目录由初始化脚本创建。双方核对 `SO_PEERCRED`，只允许 root 代理与 agentui 服务通信。`user` 和 `agentbrowser` 访问失败。操作系统用户身份不能从请求参数指定。

## 2.2　接入 vsock 和真实模板

### 2.2.1　从内到外接线

| 次序 | 打开文件和搜索词 | 操作与检查 |
| --- | --- | --- |
| 1 | [Guest Unix](../../crates/l40_api/spaced/guest/server/src/platform/unix/mod.rs) 的 `BridgeGuestMetaServer` | 在受信 vsock 监听器注册，固定 UDS 路径，不把 UI 挂到普通本地服务 |
| 2 | [meta.rs](../../crates/l40_api/spaced/guest/server/src/platform/unix/meta.rs) 的 `current_wait_ready_response` | 模板标记、进程就绪、实际支持能力三者取交集 |
| 3 | [Host 文件服务](../../crates/l40_api/spaced/host/server/src/filesystem.rs) 的 `FilesystemServer::new` | 增加 UI service 和相同的 Host 访问控制，缺能力时明确拒绝 |
| 4 | [模板](../../templates/firecracker/recipes/agent-sandbox.toml) 搜 `891`、`892` | 改为单服务 UDS 健康检查。保留 893 代理、X11 和 Chromium 启动依赖 |

### 2.2.2　先跑组件再跑 VM

```sh
cargo test --locked -p pplx-space-spaced-guest-server -p pplx-space-spaced-host-server
```

记录合格模板成功、普通镜像拒绝、服务停机拒绝、恢复后重新协商四个结果。仅看到静态图片通过时，不能勾选实机步骤。

- [ ] 仿照 [Guest Unix 注册](../../crates/l40_api/spaced/guest/server/src/platform/unix/mod.rs) 和 [Host 文件服务](../../crates/l40_api/spaced/host/server/src/filesystem.rs) 转发。Guest 保留 Host CID 校验。Host 通过 [OperationClient](../../crates/l40_api/spaced/host/server/src/guest_connection.rs) 对真实派发连接重新判断镜像资格和声明。缺少资格、旧 Guest、服务退出均拒绝。
- [ ] 升级 [模板](../../templates/firecracker/recipes/agent-sandbox.toml) 的二进制、UID、私有 UDS、代理和就绪检查。保留浏览器本地出口规则。确认受信模板声明实际支持的操作。普通命令和文件功能要回归。
- [ ] 先测 Docker 的真实 Xvfb 和 Chromium，再在授权 Firecracker VM 验证 vsock。没有 VM 时可以继续 [02 的 Session 单测](02-session.md)，保留实机项待验证。
