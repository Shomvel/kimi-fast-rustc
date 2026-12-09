# 分阶段迁移路线、Soundness 护栏与 Zen 4 验收门禁

> 返回总览：[Backend v3 架构总览](README.md) · 前置文档：[物理三层后端管线](tiered-pipeline.md) · [基于 MIR 高层语义的堆分配消除与对象重构](mir-heap-pea.md) · [核心后端升级](backend-core-upgrades.md)

本文档定义 `Backend v3` 从当前 `feat/cfg-v2` 基线演进的 **4 个独立可验收里程碑（M1 → M4）**、逐 Crate 修改矩阵、不可违背的 Soundness 护栏清单，以及在 Zen 4 上对标 LLVM `-O3` 的量化验收门禁。

---

## 1. 分阶段里程碑规划（按 ROI 排序）

原则：**每个里程碑必须独立可合入、独立通过全量正确性验证、并在四象限（编译速度 / `.text` 体积 / 通用运行速度 / 优势负载速度）中至少显著推进一维而不导致其他维度不可控回退。**

```mermaid
flowchart LR
    B["cfg-v2 基线 (0.716x 编译 / 1.266x 体积 / 1.618x 运行 cycles)"] --> M1["M1: 物理三层管线 + 体积压缩"]
    M1 --> M2["M2: 逆序模式匹配 ISel + TiedTo + IPSCCP"]
    M2 --> M3["M3: S-IR 语义堆消除 PEA + 对象重构"]
    M3 --> M4["M4: SCEV + VPlan 向量化 + Live-Range Split + CPUID 多版本"]
```

### Milestone 1：物理三层后端管线与 `.text` 体积腰斩（最高 ROI，首期落地）

- **交付内容**：
  1. 在 `kfrc-cfg-ir::summary` 与 `kfrc-cfg::program::graph` 新增 `CompileTier::{Tier0Cold, Tier1Warm, Tier2Hot}` 静态分流器（冷传播 + 启发式打分 + 可选 Sample-PGO 权重注入）。
  2. 在 `kfrc-cfg-x64` 新增 `fast_lower_cold`：Tier 0 函数跳过 `kfrc-cfg-opt` 与 Wimmer 线性扫描，单遍流式直接生成紧凑机器码 + 共享 Prologue/Epilogue Millicode + 共享紧凑 Panic Stub。
  3. 扩展 `kfrc-cfg-ir::summary::merge`（参数化跨函数合并 / Identical & Parameterized Function Merging），消除 Rust 泛型单态化冷/温副本。
  4. 扩展 `kfrc-object` 支持 `.text.hot` / `.text` / `.text.cold` 物理拆段与热冷函数跨段符号发射。
- **阶段目标（相对 LLVM `-O3`）**：
  - Top-50 编译 wall：`0.716×` → **`~0.52×–0.58×`**
  - Top-50 / Ripgrep `.text`：`1.266×` / `1.370×` → **`~0.70×–0.80×`**
  - 22-crate 运行 cycles：`1.618×` → **`~1.55×`**（受益于 `.text.hot` I-Cache 局部性提升，零性能回退）

### Milestone 2：V8 逆序模式匹配 ISel + Wimmer `TiedTo` + 全图 IPSCCP

- **交付内容**：
  1. 将 `kfrc-cfg-x64::isel` 改造为块内逆序 + `use_count` + `effect_epoch` 驱动的 O(N) 树/DAG 模式匹配，完整支持 SIB 复杂寻址、内存源 ALU/CMP、原地 RMW 更新、`movzx/movsxd [mem]`、`lea` 三操作数与 32-bit 零扩展消除。
  2. 在 `kfrc-cfg-regalloc` 引入 `OperandKind::TiedDef(u8)`，替换 `ra_bridge/operands.rs` 中对非交换 SSE2 / SHA-NI / 2-address 整数指令的 `EarlyDef` 误伤，并升级短编码 peephole（优先低 8 寄存器避免 REX 字节）。
  3. 将 `kfrc-cfg-opt::forward` 与外挂 micro-passes 收口为静态 3-Phase `CopyingPhase` Reducer Stack，并升级 `module_opt::ipcp` 为全图轻量 IPSCCP（常量步长、tag、闭世界 `&dyn Trait` vtable 去虚化）。
- **阶段目标（相对 LLVM `-O3`）**：
  - Top-50 编译 wall：维持 **`~0.50×–0.55×`**（静态 Reducer Stack 减少二次扫描抵消逆序匹配开销）
  - Top-50 / Ripgrep `.text`：**`~0.55×–0.65×`**（达成 `~0.5×–0.65×` 体积核心区间）
  - 22-crate 运行 cycles：`~1.55×` → **`~1.25×–1.35×`**（指令数从 `1.89×` 压降至 `~1.30×`）

### Milestone 3：MIR 高层语义堆分配消除（PEA + Allocation Sinking）与对象重构

- **交付内容**：
  1. 在 `rustc_codegen_kfrc` → `kfrc-body` → `kfrc-cfg-ir` 透传高保真 `HeapAllocDecl`（`HeapAllocKind::{BoxedObject, GrowableBuf, RawBytes}`、`elem_ty`、`zeroed`、`non_null`）与独立 `AliasDomain::HeapObj(AllocId)`，打破 `alloc → raw ptr` 语义黑洞。
  2. 在 Phase 1 `CopyingPhase` 落地 `PartialEscapeReducer`：支持 `VirtualObjectState` 标量替换、`BlockParam` 虚拟字段合并、冷分支逃逸时的 **Allocation Sinking（按需物化）**，并与 `Summary::nocapture_mask` 深度联动。
  3. 升级 `loops/heap_opt.rs` 为 **Loop-Carried Perceus**（循环内临时 `Vec`/`String` 缓冲提升至 preheader 复用 + 自动栈内联 `SmallVec` 缓冲）。
  4. 在闭世界 LTO 阶段启用内部结构体死字段消除（DFE）与热冷字段重排（仅限 `repr(Rust)` 且未对外暴露 ABI 的内部类型）。
- **阶段目标（相对 LLVM `-O3`）**：
  - Top-50 编译 wall：维持 **`~0.50×–0.55×`**（PEA 仅在 Tier 1 Lite / Tier 2 运行）
  - 22-crate 运行 cycles：`~1.25×–1.35×` → **`~1.05×–1.15×`**
  - 堆分配与迭代器/容器密集型 crate（`serde_json`、`toml`、`syn`、图/树遍历）：逼近甚至反超 LLVM `-O3`（`0.85×–1.00×` cycles）

### Milestone 4：Tier 2 轻量 SCEV + VPlan 通用向量化 + 热循环 Live-Range Split + CPUID 多版本

- **交付内容**：
  1. 在 `kfrc-cfg-opt::loops` 新增 `scev.rs`（仿射 AddRec 引擎），统一支撑通用 BCE、LSR、内存依赖距离与精确 trip count。
  2. 新增 `loops/vplan.rs`，利用 Rust `AliasDomain` 排他性实现零运行时别名检查的通用循环向量化（map / reduce / if-conversion / 交错访存）并统一 `slp.rs` 底座。
  3. 在 `kfrc-cfg-regalloc` 为 Tier 2 启用频率加权驱逐与冷调用边界 Live-Range Splitting，并落地 `post_ra` 热冷块物理拆段与热循环头 16B 对齐。
  4. 对 Tier 2 极少数大 trip-count 向量化热循环启用启动期单次探测的 CPUID AVX2 / AVX-512 自动多版本派发（配 `BlockFeatureGate` 验证与 `vzeroupper`）。
- **阶段目标（相对 LLVM `-O3`）**：
  - Top-50 编译 wall：稳定 **`~0.50×`**
  - Top-50 / Ripgrep `.text`：稳定 **`0.50×–0.65×`**
  - 22-crate 通用运行 cycles：**`~0.95×–1.05×`**（对齐 LLVM `-O3`）
  - 堆密集 / SIMD / 数据处理 / 文本搜索等优势负载：**`0.50×–0.75×` cycles（`1.3×–2.0×` 运行速度）**

---

## 2. 逐 Crate 影响矩阵

所有改动严格维持核心 6 个 Crate 的 **零外部依赖** 与 **`#![forbid(unsafe_code)]`** 不变量：

| Crate | 主要新增 / 修改模块 | 关键契约变更 |
| --- | --- | --- |
| `rustc_codegen_kfrc` | `convert/`, `allocator.rs`, `inmem_lto.rs` | 识别 `Box`/`Vec`/`String` 标准分配器调用与 `layout` 事实，写入 `kfrc-body`；在 LTO 阶段收集闭世界 `repr(Rust)` 类型逃逸信息 |
| `kfrc-body` | `lib.rs`（`HeapAllocDecl`、`HeapAllocKind`） | 向 `Body` 与 `Statement` 增加可选高层分配元信息，保持前向兼容 |
| `kfrc-cfg-ir` | `ir/opcode.rs`, `alias.rs`, `summary/mod.rs`, `summary/merge.rs`, `verify.rs` | 新增 `HeapAlloc` 语义元数据与 `AliasDomain::HeapObj`；新增 `CompileTier`、`nocapture_mask`；在 `verify.rs` 新增 `BlockFeatureGate` 与 `TiedDef` / PEA 不变量检查 |
| `kfrc-cfg-opt` | `phase.rs`, `reducers/pea.rs`, `loops/scev.rs`, `loops/vplan.rs`, `loops/heap_opt.rs`, `module_opt/ipcp.rs` | 静态 3-Phase `CopyingPhase` Reducer Stack；`PartialEscapeReducer`；轻量 SCEV + VPlan；全图 IPSCCP |
| `kfrc-cfg-regalloc` | `ir.rs`, `allocator.rs`, `scan.rs`, `recolor.rs` | 新增 `OperandKind::TiedDef(u8)`；Tier 2 频率加权驱逐与冷调用边界 Live-Range Splitting |
| `kfrc-cfg-x64` | `fast_lower_cold.rs`, `isel/block.rs`, `isel/match_dag.rs`, `ra_bridge/operands.rs`, `post_ra/`, `codegen/runtime.rs` | Tier 0 极速通道 + 共享 Millicode/Panic Stub；逆序模式匹配 ISel；`TiedDef` 接入；热冷物理拆段 + CPUID 多版本派发 + `vzeroupper` |
| `kfrc-cfg` | `pipeline.rs`, `program/graph.rs`, `program/shard.rs` | 编排 `CompileTier` 静态分流、全图 IPSCCP 与函数合并；确保并行分片与 `ProgramGraph` 无锁确定性 |
| `kfrc-object` | `lib.rs` | 支持 `.text.hot` / `.text` / `.text.cold` 多代码节发射、跨节重定位与对齐属性 |

---

## 3. Soundness 雷区与强制护栏清单

后端深度激进优化的最大工程风险是“罕见路径错编（miscompilation）”。下列 8 条红线必须作为设计期硬契约写入实现与 `verify.rs`：

| 编号 | 雷区模块 | 潜在 Soundness 漏洞 | 强制护栏（代码级不变量） |
| --- | --- | --- | --- |
| **S1** | **PEA / 堆消除** | 消除分配后丢失 OOM `handle_alloc_error` 行为或指针唯一性（`ptr::eq` / 地址转整数比较） | 仅允许消除常量小尺寸（`<= 256B`）且地址未暴露给 `PtrToInt` / `PtrCmp` / 外部未知调用的 `HeapAlloc`；若检测到指针身份比较，立即降级为 `Escaped` |
| **S2** | **PEA Allocation Sinking** | 物化下沉后，被推迟初始化的字段在原始写入点与下沉点之间被别名修改或覆盖 | `VirtualObjectState` 保存每个字段的 SSA `ValueId`（不可变值快照）；任何外部未知地址的 `Store` 都不能别名未逃逸的 `AliasDomain::HeapObj`；下沉时严格按当前支配点的 SSA 值写回 |
| **S3** | **Loop-Carried Perceus** | 循环内提前 `return` / `?` / `panic`（unwind）导致提升到 preheader 的复用缓冲区内存泄漏 | 必须在所有正常出口块以及 unwind landing pad 上统一插入释放（`HeapFree`）；无法枚举唯一释放支配边界的循环禁止提升 |
| **S4** | **逆序 ISel RMW / Load 折叠** | 将 `Load(addr)` 折叠到更晚的 ALU/Store 指令时，中间存在可能别名写入 `addr` 的 `Store`/`Call` | 块内单遍维护 `effect_epoch`；跨 `Call`/`Fence` 或非 disjoint `Store` 一律禁止跨界折叠 |
| **S5** | **Wimmer `TiedDef(lhs)`** | 非交换指令下 `dst` 与 `rhs` 分配到同一物理寄存器，或 `lhs` 在指令后仍活跃却被原地覆写 | `TiedDef(lhs)` 强制 `dst` 与所有 `j != lhs` 的 `Use` 冲突；仅当 `reg(dst) == reg(lhs)` 时才原地发射，否则插入 `mov dst, lhs` 且此时已由约束保证 `dst != rhs` |
| **S6** | **CPUID AVX2/AVX-512 多版本** | 在不支持 AVX2/AVX-512 的机器上误执行高阶指令，或混用 VEX/legacy SSE 触发状态切换惩罚 | 必须经 `cpuid` + `xgetbv` 双重校验 OS XSAVE 状态（YMM/ZMM 启用）；`verify.rs` 验证 `BlockFeatureGate` 严格受守卫支配；离开 AVX 块前统一插 `vzeroupper` |
| **S7** | **参数化函数合并** | 合并的两个函数地址被比较（函数指针相等性 `fn_a as usize == fn_b as usize`）导致语义改变 | 对 `address_taken` 符号保留最小 5-byte `jmp __merged_body` 唯一入口 thunk，保证函数地址唯一性 |
| **S8** | **静态工程守卫** | 误引入第三方 crate、`unsafe`、非确定性 `std::collections::HashMap` 或破坏 `LirFunction::try_seal` 边界 | 扩展 [scripts/check_static_guards.sh](../../../scripts/check_static_guards.sh) 覆盖全部新增模块；所有新增数据结构使用 `kfrc_body::fx_hash` |

---

## 4. Zen 4 四象限量化验收门禁

每个里程碑合入前必须在真实 Zen 4 Linux 基准环境运行完整回归套件（严禁仅凭微基准或局部 pass 计时放行）：

### 4.1 正确性红线（一票否决）

1. `KFRC_VERIFY=1` 下 **Top-50 生态 crate 50/50 零验证错误**。
2. **22-crate 真实业务套件 22/22 与 stock `rustc 1.94.1`（LLVM `-O3`）逐字节输出一致（bit-exact）**。
3. **Ripgrep 15.2.0 端到端 5/5 搜索场景输出与退出码逐字节一致**。
4. `kfrc-cfg-regalloc` 模糊压力测试（[stress_fuzz.rs](../../../crates/kfrc-cfg-regalloc/src/tests/stress_fuzz.rs)）新增 `TiedDef` + Live-Range Splitting 随机图验证零失败。
5. 新增 `PEA` / `SCEV` / `VPlan` / `fast_lower_cold` 定向单元测试与多版本 CPUID 强制降级测试（模拟无 AVX2/AVX-512 掩码，确认回退 SSE2 结果一致）。

### 4.2 性能与体积验收矩阵（vs stock `rustc -O3` LLVM）

| 验收指标 | 当前 `cfg-v2` 基线 | M1 门禁 | M2 门禁 | M3 门禁 | M4 最终门禁 |
| --- | :---: | :---: | :---: | :---: | :---: |
| **Top-50 冷编译 wall** | `0.716×` | `<= 0.58×` | `<= 0.56×` | `<= 0.55×` | **`<= 0.52×`** |
| **Ripgrep 15.2.0 冷编译 wall** | `0.780×` | `<= 0.62×` | `<= 0.58×` | `<= 0.56×` | **`<= 0.55×`** |
| **Top-50 `.text` 体积** | `1.266×` | `<= 0.85×` | `<= 0.68×` | `<= 0.65×` | **`<= 0.62×`** |
| **Ripgrep `.text` 体积** | `1.370×` | `<= 0.88×` | `<= 0.70×` | `<= 0.68×` | **`<= 0.65×`** |
| **22-crate 运行 cycles geomean** | `1.618×` | `<= 1.60×` | `<= 1.35×` | `<= 1.15×` | **`<= 1.02×`** |
| **22-crate 运行 wall geomean** | `1.452×` | `<= 1.45×` | `<= 1.25×` | `<= 1.10×` | **`<= 1.00×`** |
| **优势负载（SIMD/堆密集）cycles** | `1.3×–2.1×` | `<= 1.50×` | `<= 1.25×` | `<= 0.95×` | **`0.50×–0.75×`（`1.3×–2.0×` 速度）** |

> 完整门禁脚本与静态守卫检查见 [scripts/verify_all.sh](../../../scripts/verify_all.sh) 与 [scripts/check_static_guards.sh](../../../scripts/check_static_guards.sh)。
