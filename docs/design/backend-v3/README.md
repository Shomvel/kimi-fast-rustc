# `backend v3` 后端架构演进设计总览：物理三层管线、MIR 语义堆消除与核心代码生成升级

> [!IMPORTANT]
> **基线与演进定位（承接 `cfg v2` @ `feat/cfg-v2`）**：
> `cfg v2`（见 [../cfg-v2/README.md](../cfg-v2/README.md)）已完成 Crate 边界隔离、`SirFunction → LirFunction::try_seal` 单向门、一等 SSA `Vec128/256/512` 与独立多宽 Wimmer 分配器（`kfrc-cfg-regalloc`）。
> `backend v3` 聚焦**后端体系**（`kfrc-cfg-ir` / `kfrc-cfg-opt` / `kfrc-cfg-regalloc` / `kfrc-cfg-x64` / `kfrc-cfg::program` / `kfrc-object`），系统借鉴 **V8（Sparkplug / Maglev / Turboshaft）** 与 **LLVM（Middle-end SCEV+VPlan / Backend GlobalISel+GreedyRA+Outliner）** 的互补架构，在保持**核心 6 个编译器 crate 零第三方依赖**与全链路 `KFRC_VERIFY=1` 强校验的前提下，向 **0.5× 编译时间、0.5× 产物体积、追平并局部反超 LLVM（1.0×–2.0× 运行速度）** 的三难最优前沿推进。

---

## 1. 现状实测锚点与三难目标的物理边界

基于 **AMD EPYC 9Y24 (Zen 4)** 上 `feat/cfg-v2`（PR #33）全量 3 阶段 PMU 实测（vs stock LLVM `-O3`）：

| 维度 | `cfg v2` 实测基线（vs LLVM `-O3`） | 长期演进目标 | 现状瓶颈本质 |
| :--- | :--- | :--- | :--- |
| **编译速度** | Top-50 wall **`0.716×`**（后端 CPU cycles **`0.480×`**）<br>Ripgrep wall **`0.78×`**（后端 CPU cycles **`0.455×`**） | **`~0.50×`** wall | 后端算力已达 `0.48×`，但占函数总数 50%+ 的冷路径仍走完整中端 + Wimmer RA；单态化重复转换放大了固定开销 |
| **产物体积** | Top-50 `.text` **`1.266×`**（`2.95MB` vs `2.33MB`）<br>Ripgrep `.text` **`1.370×`**（`3.46MB` vs `2.53MB`） | **`0.50×–0.65×`** `.text` | 单态化副本未跨函数参数化合并；冷/panic 路径散落热函数内部；逐条 IR 翻译缺少 RMW 内存操作数融合导致平均指令长度偏大（~4.2B vs ~3.1B） |
| **运行速度** | 22-crate cycles geomean **`1.618×`**（wall **`1.452×`**）<br>Ripgrep cycles geomean **`1.530×`**（wall **`1.224×`**） | **通用 `~1.0×`；优势负载 `1.3×–2.0×` 速度（`0.5×–0.75×` cycles）** | 缺通用循环向量化（SCEV+VPlan）、缺逆序模式匹配 ISel、缺 `TiedTo` 非对称 2-address 约束与热循环 Live-Range Splitting、堆消除过晚且不支持部分逃逸下沉（PEA） |

### 1.1 关于“2× 运行速度 + 0.5× 体积 + 0.5× 编译时间”的架构前提

三者在同一函数上天然互斥，但在**整程序尺度**下可以通过两条结构规律同时逼近：

1. **95/5 极度冷热分化（借鉴 V8 Tiering + LLVM BOLT）**：
   - Rust 二进制中约 50%–65% 的函数、45%+ 的 `.text` 是冷代码（`panic_*`、`Display::fmt`、`Debug::fmt`、`Drop` 慢路径、`RawVec::grow_one`、`Err` 构造）。
   - 对 95% 冷/温代码彻底放弃昂贵优化、只追求**极速编译 + 极致压缩合并**；把省出的全部编译时间和代码预算集中投入 5% 热核心。
2. **反超 LLVM `-O3` 必须靠 LLVM 丢失或默认放弃的信息**：
   - 在同等 SSE2 baseline 与无 PGO 下，对 `flate2`/`memchr`/`ryu` 等已逼近硬件 IPC 极限的标量/带宽代码，任何传统标量 Pass 都无法凭空提速 2×。
   - `kfrc` 能够实质反超 LLVM `-O3` 的三大红利区：
     1. **MIR 高层所有权与容器语义**：在降级为裸字节分配之前执行**部分逃逸分析（PEA）+ 分配下沉（Allocation Sinking）+ 循环级 Perceus 缓冲复用 + 闭世界对象布局重构**，消除 LLVM 看不到也消不掉的堆分配与 `Drop` 热点（`serde_json`、`semver`、`ripgrep`）。
     2. **热循环微架构自动多版本（Auto Multi-Versioning）**：对 Hot 向量化循环自动生成 CPUID 派发的 AVX2 / AVX-512 / BMI2 版本（对比 LLVM 默认 `x86-64` baseline SSE2 可达 1.5×–3× 实测加速）。
     3. **热冷物理分段与轻量 Sample-PGO**：将热块连续紧排在 `.text.hot`（占满 Zen 4 32 KB L1I 与 µop-cache），冷路径沉降到 `.text.cold` 并共享 trampoline。

---

## 2. `backend v3` 全景架构（V8 + LLVM 混合参考模型）

```mermaid
flowchart TD
    MIR["rustc MIR + kfrc-body (保留 Box/Vec/String 分配语义与所有权属性)"]
    MIR --> BUILD["kfrc-cfg-ir: SirFunction (含 AllocKind / AliasDomain::HeapObj / CompileTier)"]
    BUILD --> PG["kfrc-cfg::program: ProgramGraph (跨函数 IPSCCP + 调用图冷热传播 + CompileTier 分级)"]

    PG -->|"Tier 0: ColdGlue (~50% 函数)"| T0_LOW["最小 S-IR -> L-IR 布局降级 (跳过 kfrc-cfg-opt)"]
    T0_LOW --> T0_FAST["kfrc-cfg-x64::fast_lower_cold (单遍流式 ISel + 极速线性 RA)"]
    T0_FAST --> T0_OUT["全图参数化合并 + 共享序言/尾声 Outlining + 共享 Panic Stub -> .text.cold"]

    PG -->|"Tier 1: Warm (~40% 函数)"| T1_OPT["单趟 Turboshaft CopyingPhase (1-2 轮, -Os 净增长控制)"]
    T1_OPT --> T1_LOW["MachineLoweringPhase -> LirFunction::try_seal"]
    T1_LOW --> T1_ISEL["逆 RPO 模式匹配 ISel + 快速 Wimmer RA (无分裂)"]

    PG -->|"Tier 2: Hot (~5-10% 函数)"| T2_P1["Phase 1 Reducer Stack: Inlining + PEA 虚拟对象/分配下沉 + Devirt + LoadElim + GVN"]
    T2_P1 --> T2_P2["Phase 2 Loop Engine: 轻量 SCEV -> 通用 BCE/LSR + VPlan 循环/SLP 向量化 + Loop Perceus"]
    T2_P2 --> T2_MV["热循环多版本派发 (AVX-512 / AVX2 / SSE2) + 闭世界对象字段重排"]
    T2_MV --> T2_LOW["MachineLoweringPhase -> LirFunction::try_seal"]
    T2_LOW --> T2_ISEL["逆 RPO DAG 模式匹配 ISel (复杂寻址 + RMW 融合 + BMI2/VEX/EVEX)"]
    T2_ISEL --> T2_RA["kfrc-cfg-regalloc: Wimmer + TiedTo 非对称约束 + 热循环 Live-Range Splitting"]
    T2_RA --> T2_LAY["Post-RA: 热冷块物理拆分 (.text.hot / .text.cold) + 循环对齐"]

    T0_OUT --> OBJ["kfrc-object: 多段 ELF (.text.hot / .text / .text.cold) + Safe ICF"]
    T1_ISEL --> OBJ
    T2_LAY --> OBJ
```

---

## 3. 对当前 `cfg v2` 架构的 6 大核心结构调整

| # | 调整领域 | 当前 `cfg v2` 现状 | `backend v3` 核心调整 | 参考来源 | 主要收益维度 |
| :-: | :--- | :--- | :--- | :--- | :--- |
| **1** | **端到端物理三层管线** | `OptTier` 仅控制 `max_forward_rounds`；`kfrc-cfg-x64` 无分层，冷函数也跑完整中端 + Wimmer RA | 引入全链路 `CompileTier`（`Tier0Cold`/`Tier1Warm`/`Tier2Hot`），Tier 0 彻底绕过中端走单遍流式代码生成 + 参数化合并 + `.text.cold` | **V8 Sparkplug / Maglev / Turboshaft** | 编译时间、产物体积 |
| **2** | **MIR 语义化堆分配与 PEA** | `HeapAlloc`/`HeapFree` 为无类型裸字节；`heap2stack` 位于 Phase 2 末尾、逢 `BlockParam` 即判逃逸、未接 `nocapture_mask` | S-IR 保留 `AllocKind`/`TyId`/`AliasDomain::HeapObj`；前移至 Phase 1 落地 **Virtual Object State + 部分逃逸分析（PEA）+ 分配下沉** + 循环级 Perceus + 闭世界对象重构 | **V8 Turboshaft Escape Analysis** + **Graal PEA** | 运行速度（反超 LLVM 核心区） |
| **3** | **中端可组合 Reducer Stack + 全图 IPSCCP** | `forward/reduce.rs` (~2800 行) 与 10+ 串行外挂 Pass 混排；常量 slice 长度/vtable 靠局部预览补丁 | 收口为 3 个静态组合 `CopyingPhase`（零虚调用）+ 程序图级轻量 **IPSCCP**（跨函数传播常量长度、`Option` tag、vtable、`static`） | **V8 Turboshaft ReducerStack** + **LLVM IPSCCP** | 编译时间、运行速度 |
| **4** | **轻量 SCEV + VPlan 循环/SLP 向量化** | `loops/autovec.rs` 仅匹配极少数手工模板；BCE 靠零散守卫；无通用归纳变量与依赖分析 | 引入统一 **SCEV** 驱动通用 BCE/LSR + **VPlan 风格向量化** + Hot 循环 AVX2/AVX-512 自动多版本派发 | **LLVM SCEV + LoopVectorize (VPlan)** | 运行速度（消除 2×–4× 指令差距并反超） |
| **5** | **逆序单遍 DAG 模式匹配 ISel** | `isel/{inst,block}.rs` 逐条 L-IR 翻译，仅少量手工融合，RMW/复杂寻址靠 `post_ra` 补救 | 采用 V8 式 **Reverse-RPO + Use-Count 消费模式匹配 ISel**，O(N) 一次融合复杂寻址、RMW 内存操作数、`movzx/movsx [mem]`、BMI2 | **V8 InstructionSelector** + **LLVM GlobalISel** | 产物体积（-20%）、运行速度 |
| **6** | **RA 约束细化、热循环分裂与物理布局** | 2-address 非交换指令靠粗暴 `EarlyDef`（`sha1` 多发大量 `movdqa`）；无热循环 Live-Range Splitting；冷热块混在同一 `.text` | 区分 `TiedTo(lhs)` vs `EarlyClobber`；Tier 2 热循环边界 **Live-Range Splitting**；Post-RA 热冷块物理拆段（`.text.hot`/`.text.cold`）+ 共享序言/尾声 Outlining | **LLVM GreedyRA + MachineBlockPlacement + Outliner** | 运行速度、产物体积 |

---

## 4. 文档导航

| 文档 | 核心内容 |
| :--- | :--- |
| [tiered-pipeline.md](tiered-pipeline.md) | **物理三层后端管线规范**：`CompileTier` 分级协议、Tier 0 `fast_lower_cold` 极速流式通道、全图参数化函数合并与 Outlining、Tier 1/2 预算隔离与 `.text.hot`/`.text.cold` 分段 |
| [mir-heap-pea.md](mir-heap-pea.md) | **MIR 语义堆消除、PEA 与对象重构规范**：语义化 `HeapAlloc` 与 `AliasDomain::HeapObj`、Virtual Object State 标量替换、`BlockParam` 合并、Allocation Sinking、循环级 Perceus 与闭世界字段重构 |
| [backend-core-upgrades.md](backend-core-upgrades.md) | **后端核心升级规范**：Turboshaft Reducer Stack + IPSCCP、轻量 SCEV + VPlan 向量化 + 多版本派发、V8 逆序 DAG 模式匹配 ISel、Wimmer `TiedTo` + Live-Range Splitting 与物理布局 |
| [migration-roadmap.md](migration-roadmap.md) | **面向 `cfg v2` 的分阶段实施路线图**：4 个独立可验证 Milestone、逐 Crate 改动清单、Soundness 红线与 Zen 4 四象限验收门禁 |

---

## 5. 不变量与工程红线（继承自 `cfg v2`）

1. **零第三方依赖底线**：核心 6 个编译器 crate（`kfrc-body`、`kfrc-cfg-ir`、`kfrc-cfg-opt`、`kfrc-cfg-regalloc`、`kfrc-cfg-x64`、`kfrc-cfg`）继续保持零第三方依赖与 `#![forbid(unsafe_code)]`，禁用 `std::collections::{HashMap, HashSet}`（统一 `kfrc_body::fx_hash`）。
2. **唯一单向降级门**：无论 Tier 0 / Tier 1 / Tier 2，进入 `kfrc-cfg-x64` 之前均须通过 `LirFunction::try_seal` 封口门校验（Tier 0 走精简路径同样产出合法 `LirFunction`），绝不允许 S-IR 高阶节点泄漏进机器后端。
3. **语义零妥协**：所有优化（PEA 分配下沉、Loop Perceus、自动向量化、RMW 融合、`TiedTo` 约束、对象重构）必须 100% 遵守 Rust 内存模型、panic/unwind/drop 顺序与 `KFRC_VERIFY=1` 全量校验，不静默回退 LLVM。
