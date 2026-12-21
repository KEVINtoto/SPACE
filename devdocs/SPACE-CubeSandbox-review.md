# SPACE 架构演进评审

**建议保留四个方向，重写实施顺序。** 先交付一个能安全重连的桌面工具调用，再验证一次快照能否可靠地派生多个独立环境。两者都能复用 SPACE 现有的授权、执行身份和恢复机制。共享网关、UFFD、内存超卖和多租户 Wasmtime 各有不同的失败模式，应分别立项、分别验收。

评审日期为 2026-12-16。行号指原稿《SPACE 架构演进与重构深度分析》。本地基线为 `dev/net-ebpf` 的 `2868bad61`，另标出未提交的 eBPF 工作。对照 [CubeSandbox 固定版本 07287ef8](https://github.com/TencentCloud/CubeSandbox/tree/07287ef8adbaab211a79462443f7b398f815bd54)。本评审核对了源码和文档，未实测延迟、容量或部署状态。P0 表示设计进入实施前须解决，P1 表示试点前须验证。

## 01　可直接替换原文的总论

> SPACE 以 PostgreSQL 记录生命周期意图，由控制器和节点协调执行。API 对每次授权负责，数据面承载已授权的流量，Worker 校验目标执行身份。工具调用、RL 环境和插件调用可以共享身份校验、限流、审计及流式传输，但三者分别需要动作回执、分支状态和调用级授权。网络加速可以独立演进。首轮验收应确认断线重试不会重复执行写操作，恢复后旧请求无法操作新实例，批量派生部分失败后资源仍可对账。

原文 L9–57 把当前系统、在研变更和远期设想画在一起。建议改成两张图。现状图画出 PostgreSQL、控制器、Direct 和 Kubernetes 两种执行路径以及 Worker。目标图用虚线标出新增的授权、传输和状态，各自注明写入方与恢复方。`NativeFileAccessApi` 是可选路由的现成样例，部署范围需要另行确认。参见 `docs/architecture.md:55–60,120–176,279–289`。

| 对照点 | CubeSandbox 提供的证据 | 对 SPACE 的决策 |
|---|---|---|
| 部署和调度 | [Kubernetes 的 cube-node](https://github.com/TencentCloud/CubeSandbox/blob/07287ef8adbaab211a79462443f7b398f815bd54/docs/guide/kubernetes/architecture.md#L185-L208) 按计算节点托管 Cubelet 与出口组件。节点标识可保持稳定，Pod 端点会变化 | 分开评估“是否用 Kubernetes 管节点”和“每个环境是否创建一个 Pod”。保留共享生命周期控制器，按节点能力选择执行方式 |
| 数据面 | [CubeProxy](https://github.com/TencentCloud/CubeSandbox/blob/07287ef8adbaab211a79462443f7b398f815bd54/docs/architecture/overview.md#L61-L70) 使用已发布路由，必要时请 CubeMaster 判断唤醒 | 沿用 API 决定唤醒和归属的边界。缓存或复用连接期间仍要处理授权撤销和路由换代 |
| 网络 | [CubeVS](https://github.com/TencentCloud/CubeSandbox/blob/07287ef8adbaab211a79462443f7b398f815bd54/docs/architecture/network.md#L19-L56) 分开处理 TAP、外部回包和主机方向。[CubeEgress](https://github.com/TencentCloud/CubeSandbox/blob/07287ef8adbaab211a79462443f7b398f815bd54/docs/guide/security-proxy.md#L49-L81) 处理需要 L7 检查的流量 | 借鉴分工和双向会话管理，逐项验证 SPACE 原有策略语义 |
| 分支 | [SDK 和服务端有不同的失败语义](https://github.com/TencentCloud/CubeSandbox/blob/07287ef8adbaab211a79462443f7b398f815bd54/docs/guide/snapshot-rollback-clone.md#L218-L251) | 先定批量结果、失败补偿、代次和清理，再选内存后端 |
| 插件 | [MCP 预览功能](https://github.com/TencentCloud/CubeSandbox/blob/07287ef8adbaab211a79462443f7b398f815bd54/docs/guide/mcp-gateway.md#L3-L38) 将第三方服务运行在沙箱内，由代理转发 | 平台内置工具可走原生 RPC。先用现有 VM 运行第三方服务，单独论证宿主 Wasmtime 的成本和隔离 |

## 02　P0　把路由、调用授权和重试分开

**对应 L11、157–166、228、308–309、353–355。** 这是四章共同的设计缺口。Native 文件请求可先按请求头预授权，Prepare 仍会执行鉴权，小请求可能只用一次 RPC。文件写入的指纹绑定也无法证明浏览器点击或外部 POST 已完成。

SPACE 的 `SpaceApiRouteToken` 现有用途是 `SpaceApiBridge` 和 `ServicePortIngress`，绑定单个沙箱的节点、路由代次、执行代次、激活尝试和适用时的 Pod UID。Ed25519 默认签发有效期 120 秒。原文中一个跨环境、长寿命的批次令牌和无沙箱的插件调用都需要新契约。

| 场景 | 应校验的授权范围 | 断线、重试或撤销时的动作 |
|---|---|---|
| 工具调用 | 有效主体、工作区、沙箱执行、工具名、调用 ID 与请求指纹 | 先查原调用。同键异参冲突，已发出但无回执时只对账，不重发 |
| RL Step | 批次代表可访问的环境集合。各子流分别绑定执行身份、租约、episode、序号与期限 | 复用外层连接，子流独立续期、撤销和背压。旧代拒绝，重复序号只返回可核实的原结果 |
| WASI | 独立用途和受众，绑定组织、有效主体、插件摘要、调用 ID、Worker、策略版本和预算 | Worker 校验授权，凭证服务核对仍有效的调用。访问关联 VM 还需单独的沙箱授权 |

**验收例**　一个训练批次含 A 和 B。A 回滚后，旧连接中迟到的 A 第 42 步必须被拒绝，B 的流不受影响。A 重新授权后从新代的已知位置继续，不能靠延长原令牌寿命解决。

本地依据　`proto/node/api/v1/native_file_access.proto:6–26` · `crates/l20_domain/api/route/src/capability.rs:15–18,86–116` · `crates/l20_domain/api/route/src/ed25519.rs:49–53,197–213` · `crates/l20_domain/sandbox/model/src/sandbox.rs:388–403`。

## 03　P0　更正网络方案中的三个等价性假设

**对应 L80–102、112–122、421。** 建议将第 1 章改名为“分阶段验证 eBPF 与现有出口策略的等价性”。

**转发到监听 socket 仍需要可达的路由。** CubeVS 在 [L7 分支设置 mark](https://github.com/TencentCloud/CubeSandbox/blob/07287ef8adbaab211a79462443f7b398f815bd54/CubeNet/src/mvmtap.bpf.c#L953-L964)，部署脚本仍安装 [TPROXY 规则](https://github.com/TencentCloud/CubeSandbox/blob/07287ef8adbaab211a79462443f7b398f815bd54/CubeEgress/scripts/cube-egress-iptables-init.sh#L135-L165) 和 [策略路由及本地路由](https://github.com/TencentCloud/CubeSandbox/blob/07287ef8adbaab211a79462443f7b398f815bd54/CubeEgress/scripts/cube-egress-iptables-init.sh#L192-L222)。Linux 的 [TC helper 契约](https://github.com/torvalds/linux/blob/v6.12/include/uapi/linux/bpf.h#L4293-L4319) 要求相应路由，[实现](https://github.com/torvalds/linux/blob/v6.12/net/core/filter.c#L7037-L7048) 会拒绝网络命名空间不同的设备与 socket。因此 L89 不能推导出可直接移除路由，L100 在保留现有 netns 时也不能直接指向宿主 netns 的监听 socket。可以单独研究由各 netns 创建监听 socket，再交给共享进程持有 FD。该方案仍需证明上游拨号、回包、凭证与进程故障的隔离。

**共享网关首先需要解决流量归属。** [CubeEgress 按来源 IP 查策略](https://github.com/TencentCloud/CubeSandbox/blob/07287ef8adbaab211a79462443f7b398f815bd54/CubeEgress/lua/access_phase.lua#L470-L491)。SPACE 在不同 netns 内复用 `169.254.0.21`，[ifindex 的查找也受 netns 约束](https://github.com/torvalds/linux/blob/v6.12/net/core/dev.c#L813-L833)。共享 map 不能只用 ifindex 或原始五元组。建议由节点维护网络命名空间与设备到 slot、租约代次、执行身份的可信绑定，回收前隔离旧连接和缓存。要求两个同地址环境同时连接同一目标时仍能独立换策略，slot 重用后旧流不能读取新租户的 CA、凭证、DNS 缓存或计量。

**两者的策略优先级不同。** [Cube 的全局放行优先，沙箱 allow 也先于 deny](https://github.com/TencentCloud/CubeSandbox/blob/07287ef8adbaab211a79462443f7b398f815bd54/docs/guide/network-policy.md#L55-L65)。SPACE V1 按平台硬拒绝、显式拒绝、显式允许、DNS 证据与默认动作裁决。尤其 L86、224 把两层规则合并了。域模型中的硬拒绝列表只覆盖 10.0.0.0/8 中的部分网段，链路本地例外仅指 Guest 自身。完整 RFC1918 还由打包的 nft 规则对来自 TAP 的新流执行。WASI 的宿主 HTTP 不经过该 TAP，仅调用 `egress_decision_for_socket` 无法复现全部限制。应为 VM 和宿主分别列出有效策略，用同一组地址与域名重叠案例验证。

**本地已有起点。** 未提交的 `SPACE_KIND_EBPF` 实验只为未分片 IPv4 TCP/UDP 标记透明 socket 候选，nft 仍处理 divert、TPROXY 和防转发，策略路由仍在。将其列为对照组，先测试新旧后端的启动、恢复、原始目的地址、服务端口回包、分片、策略撤销和故障时默认拒绝。验收必须包含实际通信，不能只检查 link 或 map 存在。

另有两处需改为待验证的实现草案。L84 修改帧内 MAC 后还需核对内核已记录的包类型，[IPv4 会检查该字段](https://github.com/torvalds/linux/blob/v6.12/net/ipv4/ip_input.c#L437-L449)。L87 的 [BPF_F_INGRESS](https://github.com/torvalds/linux/blob/v6.12/include/uapi/linux/bpf.h#L2253-L2267) 选择目标设备的接收路径，不能直接解释为发回 Guest。L91 的撤销验收应观察存量连接实际停止转发。

本地依据　`scripts/netgtw/ebpf/README.md:3–41`（工作区） · `crates/l40_api/node/mgr/server/src/net.rs:618–646`（工作区） · `crates/l20_domain/net/common/src/lib.rs:125–176,448–502` · `docker/space/nftables/sandbox-pre-tproxy-guardrails.json:62–96` · `crates/l20_domain/net/common/src/guest_link.rs:22–23`。

## 04　P0　先定义批量分支和回滚，再选页加载方案

**对应 L241–242、249、294–304、312–319。** 这里最值得引入的是 CubeSandbox 的用户语义。

| 操作 | CubeSandbox 的行为 | 建议 SPACE 明确的契约 |
|---|---|---|
| `clone(n)` | [Python SDK](https://github.com/TencentCloud/CubeSandbox/blob/07287ef8adbaab211a79462443f7b398f815bd54/sdk/python/cubesandbox/sandbox.py#L1366-L1394) 在部分失败时尝试销毁成功副本，再抛错。清理是尽力而为 | 有全组成功需求时作为上层编排，另行报告未清理的资源，避免宣称原子性 |
| `fork(count)` | [CubeMaster](https://github.com/TencentCloud/CubeSandbox/blob/07287ef8adbaab211a79462443f7b398f815bd54/CubeMaster/pkg/service/httpservice/cube/fork.go#L313-L358) 采集一次，[按下标返回每个分支的结果](https://github.com/TencentCloud/CubeSandbox/blob/07287ef8adbaab211a79462443f7b398f815bd54/CubeMaster/pkg/service/httpservice/cube/fork.go#L68-L110)，异步回收临时快照。[该版本](https://github.com/TencentCloud/CubeSandbox/blob/07287ef8adbaab211a79462443f7b398f815bd54/CubeMaster/pkg/service/httpservice/cube/fork.go#L32-L38) 每请求最多同时派生 8 个 | RL 首选部分成功。持久记录父操作与每个目标的稳定 ID，并按节点余量控制并发。不要照搬并发数 |
| `rollback(snapshot)` | [保留 ID，仅支持完整快照回滚](https://github.com/TencentCloud/CubeSandbox/blob/07287ef8adbaab211a79462443f7b398f815bd54/docs/guide/snapshot-rollback-clone.md#L249-L268)。[Cubelet](https://github.com/TencentCloud/CubeSandbox/blob/07287ef8adbaab211a79462443f7b398f815bd54/Cubelet/services/cubebox/rollback.go#L290-L334) 主动更新网络代次、持久化磁盘信息，并允许延迟清旧卷 | 保留逻辑沙箱 ID，隔离新旧执行。新身份、路由、网络策略、Guest 和 Runner 均就绪后才接受下一步 |
| 跨节点恢复 | [本地可用与远程就绪分开](https://github.com/TencentCloud/CubeSandbox/blob/07287ef8adbaab211a79462443f7b398f815bd54/docs/guide/cross-node-snapshot/requirements.md#L46-L59)，还要核对机器兼容性 | 首版只承诺同节点恢复，节点丢失明确报告环境丢失。将来导出后再凭完整性和兼容性证据允许跨节点 |

**SPACE 起点。** 对 `count=1` 和磁盘派生的诊断成立，需注明这是 ECW 的 `/sandboxes/{sandboxID}/fork`。Direct 的已知缺口是把持久化 fork 磁盘恢复为新沙箱。`CloneFromDonor` 面向池内已暂停的 donor，执行了调用方和所有者校验、加锁、重新捕获与发布补偿。权限检查在 RPC 边界。`CloneTree::copy` 负责文件操作，底层 reflink 允许退到稀疏复制。`restore_instance_snapshot` 只接受内部前缀并要求运行时已停止，负责磁盘恢复。以上函数均不足以单独提供面向用户的完整回滚。

**建议在原文加入一个失败案例。** 申请四个分支，三个成功，一个未获准入，结果返回前控制器重启。重试相同幂等键时，按原操作恢复四项结果，已成功的三个 ID 不变。只对明确未执行的那一项重新申请，结果不明的先查节点。父快照在所有创建尝试和依赖释放前不能删除。用户要全组放弃时，单独跟踪各子项清理状态。

**一致性边界。** 一次捕获应绑定同一时点的磁盘、内存、vmstate、执行环境及来源代次。让父 VM 恢复运行前，固定供子实例读取的不可变版本，包括数据和所有权。Guest 冻结与宿主写回作用于不同缓存层。临时性可以放宽断电后的持久性，仍需证明正常运行中恢复的数据一致。在此之前保留宿主同步和发布屏障。初期仅接收可安全克隆的模板，重新建立外部连接、凭证与随机状态。浏览器登录态、未决动作、共享可写卷及外部副作用必须有明确的继承或拒绝策略。

本地依据　`crates/l40_api/api/src/routes/e2b/router.rs:268–272` · `crates/l40_api/public/operation/engine/src/fork_operations.rs:185–194` · `crates/l40_api/api/src/fork_operation_executor.rs:625–665` · `crates/l40_api/sbx/mgr/server/src/service/grpc_pool_wait_clone.rs:730–856,911–961` · `crates/l40_api/node/mgr/server/src/clone_tree.rs:125–160,194–199` · `crates/l10_foundation/reflink/src/lib.rs:150–178` · `crates/l40_api/node/mgr/server/src/service/snapshots.rs:1326–1391` · `crates/l40_api/node/mgr/server/src/service/control.rs:69–81` · `docs/native-template-runtime.md:186–193`。

### P1　把 UFFD 从必选组件改成对照实验

SPACE 的客户端已经请求 `Diff`，恢复时开启脏页跟踪，内存后端为 `File`。普通恢复路径可把内存文件绑定进 jail。[Firecracker 文件恢复](https://github.com/firecracker-microvm/firecracker/blob/main/docs/snapshotting/snapshot-support.md) 已使用 `MAP_PRIVATE` 按需加载并写时复制。增量文件通常依赖有序基线，不能把任意一层当成可单独恢复的完整内存。Cube 的[快照实现分析](https://github.com/TencentCloud/CubeSandbox/blob/07287ef8adbaab211a79462443f7b398f815bd54/docs/blog/posts/2026-06-25-cubesandbox-snapshot-clone-rollback-deep-dive.md#L154-L178) 也区分了文件页与写后的私有页。

建议用相同模板和工作集比较三组。A 保留现有每分支文件和 File 恢复。B 在运行时允许且能隔离后续增量写回时，让多个实例只读映射同一不可变基线，另存各自变更。C 才引入 UFFD。reflink 的共享磁盘块不能证明共享驻留页，[UFFDIO_COPY](https://docs.kernel.org/admin-guide/mm/userfaultfd.html) 也只承诺复制内容。记录 PSS、节点总内存增量、首轮缺页、首个可用 Step、持续写入后的峰值与页服务失效结果。若 B 已达目标，只在稀疏远端读取等明确需求下继续 C。

本地依据　`crates/l10_foundation/firecracker/api/src/lib.rs:85–91,511–532` · `crates/l40_api/node/mgr/server/src/service/snapshots.rs:830–893`。原文的 `clock_realtime` 字段仅在 x86_64 分支设置。固定测试种子、模拟网络可改善可复现性，仍需检验并发、时钟和外部状态。应用随机种子与系统安全熵应分开。

## 05　P0　Direct 试点要先补足放置和回收条件

**对应 L286–292、316–319、423。** 把专用节点池列为部署目标。当前 `node_group_placement` 按 Kubernetes feature 编译。Direct 文档另列出指定 node pool、持久化 fork 恢复、退出时的代次校验与失败重试、节点排空、环境绑定和网络槽余量等缺口。单独设置 `rl-direct` 不能证明隔离或容量约束已生效。

采用 [Cube 按节点部署](https://github.com/TencentCloud/CubeSandbox/blob/07287ef8adbaab211a79462443f7b398f815bd54/docs/guide/kubernetes/architecture.md#L185-L208) 的对照思路。业务层统一拥有放置、批量准入、租约、重试、代次、回收。适配器报告能力并负责节点上的具体动作。Direct 可在隔离的试验节点先验证本地执行。涉及两个后端的新动作都要列明支持情况，不支持时在可判定的最早阶段明确拒绝，不能悄悄改用远端或普通持久化路径。

`lease_ttl` 到期只能触发回收意图。先停止续期和新工作，再校验持久化的执行身份，按代次停止对应实例，确认运行时静止及引用释放后才回收磁盘和槽。迟到的旧回收任务不得影响重新分配的实例。网络分区、控制器重启、训练器消失和节点永久丢失需分别定义处理结果。允许丢弃本地数据时，仍要保留最小的控制面所有权、配额和回收记录。

本地依据　`crates/l40_api/substrate/placement/src/lib.rs:1–10` · `crates/l40_api/substrate/direct/src/lib.rs:97–115` · `crates/l40_api/api/src/controllers/substrate/AGENTS.md:27–66` · `crates/l40_api/node/mgr/server/README.md:1–20`。

## 06　P0　迁移 Agent 时保留动作回执与单一写入方

**对应 L333–340、353–355、377–399、405–409、420。** 支持保留 `root/spaced`、`agentui`、`agentbrowser`、`user` 四类身份，先让 `spaced` 作为薄代理。不必同时合并两个桌面进程、替换外部 API、引入 S3 和切换权限模型。

**反例**　浏览器已提交表单，回执到达前数据面重启，用户用同一调用 ID 重试。Guest 互斥锁可以让两个点击先后发生，无法证明第二个点击多余。恢复更早的快照还可能让 Guest 回执和 `boot_id` 一并回到过去。

当前 Gateway 在发送动作前先持久化 pending，结果不明时按原服务、启动身份和动作 ID 追认。建议把这个责任放进共享的调用记录，保留 `OUTCOME_UNKNOWN`、同键异参拒绝、取消确认和脱敏回放。用稳定的逻辑调用 ID 做跨重试去重，另存本次派发的执行代次、启动身份与动作 ID。换代不应自动产生一次新的点击。Guest 端负责互斥和回执，控制面负责跨进程恢复。

| 迁移点 | 最小可行改动 | 回退或异常行为 |
|---|---|---|
| 桌面传输 | 先加只读截图 RPC 和分块上限，按连接协商操作。桌面能力依赖可信模板和实际服务，不能让所有 Linux Guest 默认宣告 | 新 Host 遇旧 Guest 或无桌面模板，明确拒绝新能力。覆盖旧 Host 与新模板、休眠快照恢复。已发出的写操作不经旧渠道重试 |
| 动作与工作区 | 每个工作区只选一个写入方，按原工作区保留 session、角色、调用及制品归属 | 新旧入口分流。切换前停止接单，处理 pending，迁移或保留可读取的旧状态。新入口回滚时也要能识别新回执 |
| 出口与制品 | 第一版保留浏览器代理、策略版本与 Guest UID 规则。对象存储处理字节，记录主体、摘要、有效期与回收状态 | 解绑控制端口不改变浏览器出网。主机 TAP 看不到 Guest 本地回环。上传中断、越权读取、过期清理各自验收 |
| MCP | 平台自有工具作为薄适配层，保留 Origin 校验和主体约束。第三方 MCP 服务放在受限沙箱 | [Cube 的预览方案](https://github.com/TencentCloud/CubeSandbox/blob/07287ef8adbaab211a79462443f7b398f815bd54/docs/guide/mcp-gateway.md#L21-L38) 可作边界参考，模板内 root 启动方式不宜直接移植 |

`PrepareSuspend` 清理桥接客户端和刷新文件系统，[Firecracker 恢复时既有 vsock 连接会断开](https://github.com/firecracker-microvm/firecracker/blob/main/docs/snapshotting/snapshot-support.md#vsock-device-reset)。应把“无缝衔接”改成“重连、重新协商、核对回执，再恢复接单”。`l30_storage/storage/vend/store` 只查询组织的存储凭证身份，制品上传和删除仍需对象存储实现。

本地依据　`agent-execution/README.md:93–101,112–117,145–164` · `agent-execution/crates/gateway/src/tools/ui.rs:44–82,121–181` · `agent-execution/docker/agent-sandbox-dev/guest/agent-sandbox.nft:1–18` · `crates/l40_api/spaced/host/server/src/guest_connection.rs:119–209` · `crates/l40_api/spaced/host/server/src/meta.rs:176–232` · `crates/l40_api/spaced/guest/server/src/platform/unix/meta.rs:147–154` · `crates/l30_storage/storage/vend/store/src/lib.rs:1–34`。

## 07　P0　WASI 需要独立的制品与凭证信任链

**对应 L133–140、174–202、206–229、422。** 保留“只向插件开放受控宿主 HTTP”的思路。先以无网络、无凭证、无 VM bridge 的纯计算插件验证收益，再决定是否引入共享 Worker。Cube 的 MCP 方案能作为 VM 对照组，不能为 Wasmtime 的冷启动或隔离效果背书。

1. **明确谁有权发布原生代码。** [Wasmtime 的组件反序列化](https://docs.wasmtime.dev/api/wasmtime/component/struct.Component.html#method.deserialize_file) 继承[模块加载的安全前提](https://docs.wasmtime.dev/api/wasmtime/struct.Module.html#method.deserialize)。`AuthenticatedFile::open_catalog` 验证既有文件和独立固定的摘要，不负责给任意下载文件建立可信来源。[fs-verity](https://docs.kernel.org/filesystems/fsverity.html) 需要可信的预期摘要。只接受原始 Wasm，受控构建器签发包含源码、WIT、AOT 摘要、架构、引擎配置和版本的清单。执行端校验发布者与授权，确保加载的始终是验证过的不可变对象，避免按可替换路径再次打开。验证失败则拒绝或从经核准的原始 Wasm 重新编译。
2. **单独限制宿主调用。** [Wasmtime 的 epoch 和 fuel](https://docs.wasmtime.dev/api/wasmtime/struct.Config.html#method.epoch_interruption) 不能中断阻塞的宿主操作。总截止时间应覆盖排队、DNS、连接、响应体、输出背压和取消清理。每次调用创建独立 Store 和资源表，隔离主机句柄、连接池和凭证，验证超时后可回收。删除“彻底阻断跨租户残留”的承诺。
3. **保留凭证授权的证据。** L165 使用 invocation ID，L228 的元组却丢掉了该字段。当前 credmgr 根据受信的执行记录校验调用节点、执行代次与策略，解析后再读一次。插件需要同等可核对的调用记录或授权，并将凭证限制到允许的目标、方法和路径。禁止从插件自报的 org 或策略引用直接取密。`SanitizedRequest` 目前仅 `pub(super)`，`allows_dns_query` 是网关中的布尔判定函数。先抽出共享的请求校验与策略决策，再由各宿主适配器执行解析和连接。
4. **确定版本边界。** 若只做独立插件调用，可先版本化插件发布清单和 Worker 能力。若确实增加 `EnvironmentDefinition` 必需语义，按仓库契约升 schema，分别处理 wire、身份哈希、已落盘定义和旧读者。`RuntimeControl` 的 VM 状态、暂停与启动接口不会自然提供函数调用。WIT 草图中需要补齐请求、结果和错误类型，把可选 bridge 拆成独立 world 或明确的拒绝实现。[WIT 规范](https://github.com/WebAssembly/component-model/blob/main/design/mvp/WIT.md) 可作校验依据。

本地依据　`crates/l40_api/node/runtime/core/src/authenticated_source.rs:18–24,64–83` · `crates/l40_api/credmgr/server/src/credential_injection_authority.rs:71–95,178–249` · `crates/l40_api/net/gateway/server/src/tcp_proxy/routing_headers.rs:98–104` · `crates/l40_api/net/gateway/server/src/egress.rs:202–210` · `crates/l40_api/node/runtime/core/src/control.rs:62–75` · `docs/execution-environments.md:81–101,344–360,465–479`。

## 08　P1　把性能数字改成可复核的实验

**对应 L98–101、139、202、215、241–245、290–313。** 区分硬约束、可调默认值、条件推算与目标。原稿对消除每步启动进程的判断有价值，建议先用现有的孵化接口做基线。

| 原稿表述 | 可确认的事实 | 建议改写或实验 |
|---|---|---|
| 10,000 个环境补槽需要 50 分钟以上 | 5 秒是默认协调周期，16 是全局同时在建上限。每轮数量还取决于目标缺口、`refill_per_tick` 和剩余 warming 预算 | 若额外假设每轮仅补 16 个，625 轮约 52 分钟。此为场景推算。分别测建槽速率、Ready 速率、已有池命中率和冷建回退 |
| 每步 3 次 PG 写、100% 路由未命中 | 新会话、绑定、退出是三个逻辑阶段。首次等待退出记录有 3 秒预算，后台可重试。路由按会话等字段查缓存，绑定会主动失效旧路由 | 对比“每步新命令”和“每个 episode 一个常驻进程”。分别记录 SQL 写语句、提交、WAL、缓存命中和每步端到端分位数 |
| 每沙箱最多 2 个进程启动、每组织 5,000 条流、每节点 300 个沙箱 | 8 个 payload 预算单位、Start 占 4 个，约束预解码阶段。5,000 是单数据面实例的组织默认值，300 是可配置的网络槽默认数。Prepare、Restore、Filesystem 的并发数也是可调默认值 | 列明作用域、占用时长和配置。分别压测并发创建、稳定驻留和同时执行，记录拒绝与排队 |
| 单节点 1,000–2,048 个环境、内存节省 5–10 倍 | 256 GiB 均分给 1,024 或 2,048 个环境，毛预算分别为 256 或 128 MiB，尚未扣除宿主和服务 | 测空闲、解释器、编译测试和浏览器四个负载，记录节点内存、PSS、脏页增长、PSI、OOM、磁盘水位和可恢复容量。先保留现有增长预留 |
| 128 netns 亚毫秒、插件冷启 2 ms、恢复 15–30 ms、Step 1–3 ms | 暂无同环境样本支持这些结论 | 分开测全量巡检与单项校验、冷拉取与热实例化、VMM 恢复与首个有效响应、空操作与真实动作。包括排队、超时及失败率 |

[CubeSandbox 收录的 Unisound RL 案例](https://github.com/TencentCloud/CubeSandbox/blob/07287ef8adbaab211a79462443f7b398f815bd54/docs/blog/posts/2026-09-01-unisound-rl-rollout.md#L13-L17) 对口径的区分值得沿用。其 [v0.6.0 测试配置](https://github.com/TencentCloud/CubeSandbox/blob/07287ef8adbaab211a79462443f7b398f815bd54/docs/blog/posts/2026-09-01-unisound-rl-rollout.md#L51-L79) 为 128 核、251 GiB，单环境 1 核、4 GiB。文中报告无超卖边界约 58、调度上限约 117、实测稳态约 80–100。该组数字仅代表对应的 SWE 负载，不能用作 SPACE 的容量预测。

**最小实验**　固定模板、硬件、并发、动作及输出大小，A 每步创建命令，B 使用已有 `process-sessions` 和 WebSocket 驱动一个常驻 Runner，C 在 B 上增加多环境复用。B 的 `InputAccepted` 只确认输入，Runner 须返回带序号的完成结果。分别计量首次就绪、每步 p50/p95/p99、成功步数每秒、每千成功步成本、重连期间未决结果和回收耗时。若 B 已满足目标，暂缓 C。`process-sessions` 是孵化接口，不能直接向训练客户端承诺兼容性。

本地依据　`crates/l40_api/cluster/controller/server/src/warm_pool.rs:113–137,438–445,1417–1429` · `crates/l40_api/data/plane/server/src/native.rs:109–165,1151–1221` · `crates/l40_api/data/plane/server/src/native/websocket.rs:1322–1362` · `crates/l20_domain/public/api/src/routes.rs:224` · `crates/l20_domain/spaced/guest/protocol/src/process_limits.rs:1–6` · `crates/l40_api/data/plane/server/src/lib.rs:155,173` · `crates/l50_app/data/plane/svc/src/main.rs:65–70` · `crates/l40_api/node/mgr/server/src/net.rs:15,304` · `crates/l40_api/node/mgr/server/src/run.rs:75,413–415` · `crates/l40_api/node/mgr/server/src/lifecycle_limiter.rs:88–104`。

## 09　建议替换原文第 5 章的路线图

**对应 L414–423。** 所有新增客户可见行为默认关闭。下表顺序代表优先级，网络与插件均可独立试验。先验证读端、再开启写端。每次回滚列明存量数据由哪版软件读取，在途任务由谁接手。文中的“回滚”要标清对象。环境 rewind 恢复运行状态，发布回滚切换软件版本。SPACE 的 pause/resume 保留驻留 VM，suspend/restore 才会释放资源并从快照恢复。

| 工作 | 最小交付 | 放量证据 | 回退路径 |
|---|---|---|---|
| 1　Agent | 同一工作区只读截图经 vsock，然后接一个有副作用的动作 | 新旧 Host、Guest、休眠快照矩阵。断线、双副本和取消竞态下无重复动作 | 关闭新工作区准入，保留原入口。已切换的工作区先处理 pending，保留能读新状态的服务，禁止盲切 |
| 2　RL 交互 | 在现有 VM 上验证常驻 Runner，独立核算控制面与数据面开销 | 断流后按序号对账，过期授权拒绝，慢环境不拖住同批其他流 | 停新 episode，允许旧流排空。下一轮可回到命令基线，不重复当前步骤 |
| 3　同节点分支 | 先做 `1→2`、一次完整一致性捕获、逐项结果和非裁剪回滚，沿用 File 后端 | 父实例可继续、兄弟写入隔离、重试不增生、旧代拒绝、节点重启可对账 | 停新派生，保留能读引用与代次的控制器，待使用者释放再回收。原 ECW 磁盘 fork 保持兼容 |
| 4　网络 | 先验证已有分类器，依据剖析结果挑选一项可独立回退的优化 | 规则等价、网关失效时拒绝、slot 复用、版本混跑、完整启动和恢复数据 | 停该节点接新租约，确认排空及原生 nft socket 等依赖可用后恢复匹配的镜像和配置。验证 nft 规则与流量再接单 |
| 5　WASI | 纯计算试验通过后，再依次开放受控 HTTP、凭证、沙箱委托 | 非可信 AOT 拒绝、宿主超时终止、租户隔离、旧读取方行为和缓存版本验证 | 停新注册和调用，排空任务，保留能处理已写新格式的读取方。旧引擎只读取匹配的缓存 |

在退役旧组件之前，单独核验部署与回滚目标。可借鉴 [Cube 按版本并存的运行组件](https://github.com/TencentCloud/CubeSandbox/blob/07287ef8adbaab211a79462443f7b398f815bd54/docs/guide/component-multiversion.md#L18-L56)，保留旧模板或休眠快照需要的可执行版本。对 BPF 持久化 map，还应记录旧数据迁移中断的处理，[Cube 的迁移顺序](https://github.com/TencentCloud/CubeSandbox/blob/07287ef8adbaab211a79462443f7b398f815bd54/CubeNet/cubevs/migration.go#L95-L103) 是一个具体参考。切换开关无法撤销写入、复活旧连接或自动转换格式。

### 编辑清单

- 原稿包含 85 处本机 `file://` 链接，去掉机器路径后对应的 58 个仓库路径均可找到。对外发布时换成仓库相对链接或固定提交链接，并把不连续的行号拆成独立锚点。
- 对每项结论注明“代码事实 / 工作区实验 / 目标 / 已测结果”。把“已投产”“100% 确定性”“无回滚污染”等换成适用范围、依赖和失败行为。
- 第 1.4 节的 crate 清单保留为候选布局。`l10_foundation` 只放无 SPACE 业务语义的通用机制。slot 身份、防火墙策略映射等归属由领域语义和 I/O 决定，见 `crates/l10_foundation/AGENTS.md:1–5,30–37`。
- 将总览留给架构决策。另附工具动作、批量分支、网络后端和 WASI 四份设计记录，每份都列出状态持有者、兼容矩阵、失败案例、性能对照与回滚条件。
