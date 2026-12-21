Google Cloud 公布的 Agent Substrate + env-rl 面向大规模 Agentic RL（强化学习）与评测场景，核心突破在于在 Kubernetes 之上抽象出专用有状态 Actor 控制面，配合按需块级镜像流式加载（Nydus / GKE Image Streaming）、高密度内存超售与亚秒级快照/克隆，在单标准 GKE 集群（628 台 VM / 11,800 vCPU）上实现了 100 万+ 并发沙箱、55 TB（36,840 个）异构镜像按需流式启动、P95 冷启动 0.68s、P99 同节点恢复 0.59s、每 vCPU 85+ 活跃沙箱（185.5 驻留）且 657 万任务零失败。

对照当前本地 SPACE 代码库（Rust 分层架构 + Firecracker microVM），SPACE 在强内核隔离、btrfs 流式快照上传、Firecracker Balloon、Egress Profile/TLS 治理以及去 Pod 化的 DirectSubstrate 雏形上已有扎实底座，但在高频 RL Churn 控制面吞吐、万级大镜像按需流式加载、内存级亚秒克隆（Fork）及 RL 专用编排/评测栈上存在明显代差。

核心能力对比与差距总览

维度	Agent Substrate + env-rl	SPACE 现状（基于本地代码库）	核心对齐方向
控制面与调度	K8s 仅管节点/网络/IAM；上层专用 Actor 控制面复用 Worker，支持 atenet-router 请求停靠（Request Parking）与 >5,000 ops/s 持续吞吐	K8s 模式仍为 1-Sandbox-1-Pod；已有无 Pod 的 DirectSubstrate，但缺失 Fork/Drain/Pool 等能力；强依赖单库 PostgreSQL 与 leader dispatcher	将 DirectSubstrate 补齐为生产一等公民，引入分片/内存态高频调度与 Data Plane 请求停靠
多 TB 异构镜像	Image Streaming 插件（GKE Image Streaming + Nydus）按需流式拉取块，支持 36,840+ 个独立镜像（55 TB）免预热启动	rootfs.ext4 + btrfs（默认 NoCoW）+ 静态 Warm Pool；未命中缓存时走全量 pull_on_create（超时 600s）	引入 Nydus/EROFS/FUSE + virtio-fs/blk 块级按需流式 rootfs，叠加 RL Lookahead Prefetch
密度与轨迹分支	>85 active / 185.5 resident per vCPU；自动空闲内存换出；亚秒级 checkpoint / restore / clone 分支	支持 Pause/Suspend、Firecracker Balloon 与 btrfs-send 流式上传；但默认 6h 空闲挂起，且 /fork 仅支持 S3 磁盘拷贝+冷启动	缩短 RL 空闲挂起至秒级、启用 uffd 懒加载恢复、实现 1:N 内存+磁盘 CoW 克隆并转正 checkpoint/rollback
安全与凭证治理	gVisor/microVM；每 Actor SPIFFE/JWT 身份；沙箱内零凭证，由 atenet-egress 外部注入并做可插拔 PEP，避免 K8s NetworkPolicy 爆炸	Firecracker 强隔离；net-gateway 支持 Egress Profile 与 TLS 拦截/免除；credmgr 目前仅做宿主机 S3 STS 令牌交换	将网络隔离完全下沉到 node-mgr（nftables）+ net-gateway；扩展网关侧沙箱外置凭证注入与防作弊审计
RL 编排与观测	env-rl（ate-env）对接 verl/Ray/Harbor，提供 prefetch/lookahead_steps 及 4-Scope（rl/sandbox/substrate/k8s）压测与 Trace 框架	通用 Native HTTP/SSE API + ECW（E2B 兼容）；具备基础设施指标与单机生命周期压测脚本，无 RL 训练器适配层	构建面向 verl/Ray/Harbor 的轻量 RL SDK、批量生命周期原语，以及拆分 rollout 与 grading 的 4-Scope 压测体系

1. 控制面与调度：将 DirectSubstrate 升级为高吞吐 Actor 编排层

Agent Substrate 突破百万级并发的关键在于避免让 K8s kube-apiserver 和 kube-scheduler 承接高频沙箱创建/暂停/销毁。SPACE 在 crates/l40_api/substrate/direct/src/lib.rs 中已经设计了直接通过 gRPC 拨号 worker node-api、不创建 K8s Sandbox Pod 的 DirectSubstrate，且具备完善的 route_generation/execution_generation 单调围栏和 restore lease 机制。建议优先沿这条路线演进：

1. 补齐 DirectSubstrate 的核心功能缺口：对照 direct/src/lib.rs 中已列出的 Gaps，优先补齐 Fork 磁盘恢复、Node-pool 亲和调度、Cluster 级 Warm Pool 与 admission-time slot claim、Node Drain/Evacuation 驱逐，并将 space-cluster-controller 中目前仅限 K8s 运行的 reconciler（orphan 清理、failed-row 修复、retire 重试）抽象为 substrate-agnostic，使其可以直接运行在 K8s DaemonSet 管理的标准 VM 节点池之上。
2. 缓解控制面数据库与轮询瓶颈：SPACE 当前通过 PostgreSQL 持久化所有异步操作（虽已有 SPACE_NATIVE_INLINE_OPERATIONS_ENABLED 允许 API 进程内联执行 create/wake，但仍受单库行锁与事务吞吐上限约束）。面向 RL 的高 churn 场景，可为短暂型 RL 沙箱提供轻量快速路径（ephemeral / batched-commit 模式），并借鉴 Agent Substrate 的 atenet-router，在 space-data-plane-svc / Ingress 路径强化 Request Parking：当请求命中已挂起的沙箱时直接挂起连接并触发同节点唤醒，恢复后无缝转发，减少 RL worker 轮询 operation ID 带来的控制面放大。

2. 海量异构镜像：从全量 rootfs.ext4 拉取转向按需块级流式加载

SWE-bench、R2E-Gym、Harbor Terminal-Bench 等 RL 任务集的特点是“每个任务一个独立 commit 的 GB 级镜像”，传统按 template_release + vcpu + memory_mib 绑定的 Warm Pool 无法覆盖数万个低复用率镜像。SPACE 当前在节点未命中本地模板缓存时只能回退到全量 pull_on_create，这会直接拖垮同步 RL 的 step 耗时或导致异步 GRPO 的 policy staleness。

1. 引入块级按需流式 Rootfs 后端：在 template-manager 与 node-manager 中增加基于 Nydus (RAFS) / EROFS + FUSE（经由 virtio-fs 或 user-space block/NBD） 的只读镜像层加载能力，节点启动 Firecracker 时只拉取任务实际读取的块，配合本地 btrfs/dm-thin 可写层，避免全量解压 rootfs.ext4 落盘。
2. OCI 直通与元数据预取：目前 SPACE 导入 OCI 镜像需要经过 build-mgr 转换并重新发布模板。对齐 RL 场景，应支持直接引用 OCI/Nydus 镜像 digest 启动沙箱，并在调度层增加类似 env-rl 的 Lookahead Prefetch 接口：RL 调度器提前把下一批 rollout 的 image_digest 列表下发给目标节点，异步预热镜像元数据与热点块，再将任务亲和调度到对应节点。

3. 计算密度与轨迹分支：秒级空闲换出与内存级 1:N Clone

RL 沙箱在多轮交互中绝大部分时间处于等待 LLM 推理的空闲态（think-time），同时 GRPO、MCTS 等算法需要从同一中间状态高频分叉出多条轨迹。

1. 面向 RL 的高密度超售与激进休眠：SPACE 默认空闲 6 小时才触发 Suspend，对 RL 过于保守。可新增 RL Auto-Lifecycle 策略：在命令执行结束、等待下一次 API 调用的几秒到几十秒内自动触发内存/状态快照并释放 vCPU/RAM；同时利用 SPACE 已支持的 Firecracker Balloon（hint + report） 与 live vCPU quota 调整，在沙箱处于等待推理状态时主动回收空闲页并压降 CPU 配额，结合宿主机 cgroup/PSI 压力感知防止单个失控编译任务引发整机 OOM。
2. 亚秒级同节点恢复与内存级 Clone/Branch：
  ⚬ 在 sbx-mgr 恢复路径上引入 Linux userfaultfd（uffd）按需分页恢复，使同节点 Suspend → Wake 无需等待完整内存文件读入即可响应首条指令，对齐 P99 < 600ms 目标。
  ⚬ SPACE 当前的 /fork 仅支持基于 S3 持久化磁盘对象的冷启动，且单 worker 受 1 active + 4 waiting 的 server-side copy 队列限制（见 docs/snapshot-upload-streaming.md）。针对 RL 轨迹分支，需要新增同节点内存+磁盘 CoW Clone 原语（共享只读内存快照页 + btrfs subvolume 写时复制磁盘），实现毫秒/亚秒级 1:N 分支；同时将 SPACE API 中目前隐藏的 incubating checkpoint / rollback 接口转正，支持单沙箱内快速回滚重试。

4. 安全隔离与网络治理：防 Reward Hacking 与沙箱外置凭证注入

RL 场景下模型会主动试探环境漏洞、通过公网搜索答案或探测相邻文件系统来“刷分”（reward hacking）。

1. 彻底去除每沙箱 K8s NetworkPolicy：在百万级沙箱规模下，为每个沙箱维护 K8s NetworkPolicy 会压垮 CNI 与控制面。SPACE 在 node-mgr 侧已实现基于 Linux netns + nftables 的并行隔离（linux_containment_benchmark），应将其与 net-gateway 结合作为 RL 模式的默认网络平面，默认完全拒绝公网出站与沙箱间横向访问，仅允许通过 egress-profiles 精确放行必要的内部制品库或评测依赖。
2. 扩展“沙箱内零凭证”的代理注入能力：目前 SPACE 的 credmgr 主要为宿主机服务签发 S3 短期 STS 凭证（docs/space/design/credential-token-exchange.md），尚未覆盖沙箱内业务调用外部 API/Git 仓库时的零凭证模式。建议参考 Agent Substrate 的 atenet-egress，为每个沙箱颁发宿主机侧绑定的短生命周期身份，在 net-gateway 终止 TLS（或针对特定目标）时完成凭证注入，并预留可插拔的策略检查钩子（PEP），使沙箱内部完全不接触真实密钥。

5. 对齐 gke-labs/env-rl：RL 训练器适配层与 4-Scope 压测体系

env-rl 的价值不仅在于底层 Substrate，还在于把沙箱能力无缝接入 RL 训练闭环和量化门禁：

1. 提供 RL 原生编排接口与训练器适配：在现有 Native/ECW API 之外，提供面向 verl / Ray / Harbor 的轻量 Python Rollout SDK（参考 env-rl 的 ate-env），原生支持批量创建（Batch Create）、快速环境重置（Reset to Base Snapshot）、轨迹分叉（Branch/Clone）以及独立的评测执行（Grading）接口，减少训练器侧的胶水代码。
2. 建设 4-Scope 观测与五维回归基准：参考 env-rl 的 cmd/benchmarking/bench，在 SPACE 现有观测体系（docs/observability.md）基础上补齐覆盖 RL Trainer → Sandbox/API → Node/Substrate → Host/K8s 四层的被动 SDK Trace 注入（支持直接透传进 Ray worker 环境变量而无需改动训练器核心），并在 Trace 中显式区分 agent_exec（模型交互执行） 与 phase=grade（奖励打分） 耗时。同时将 scripts/benchmarks/bench-sbx-lifecycle.sh 升级为五维生产门禁测试：多 TB 异构镜像流式启动、持续高 churn、冷启动/唤醒 P95/P99 长尾、高密度超售稳定性、持久化零失败率。

建议推进优先级

1. P0（架构打底，解锁 RL 规模与延迟）：补齐 DirectSubstrate 核心缺口（Fork/Drain/Reconcilers）以摆脱 K8s Pod 瓶颈；落地同节点 uffd 懒加载恢复与秒级空闲自动 Suspend；推出同节点内存+磁盘 CoW Clone 原语并转正 checkpoint/rollback。
2. P1（解决 SWE-RL 万级镜像与训练器集成）：在 template-manager/node-manager 引入 Nydus/EROFS 按需块级流式 rootfs + Lookahead Prefetch；构建对接 verl/Harbor 的轻量 RL SDK 与 4-Scope 基准测试套件。
3. P2（大规模生产硬化）：在 net-gateway 补齐沙箱外置凭证注入与可插拔 PEP；针对百万并发优化控制面 PostgreSQL 热路径（批处理/分片/ephemeral 快速模式）与 Data Plane Request Parking。

如果你打算先在本地 Kind/Tilt 环境或某个具体模块（例如 DirectSubstrate 补齐、Nydus 流式镜像接入，或内存级 CoW Clone 设计）动手落地，我可以帮你进一步拆解到具体的 SPACE crate 改造清单和 Proto/API 变更方案。