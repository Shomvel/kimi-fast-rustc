# `cfg v2` 全程序图 `ProgramGraph` 规范

本文档细化 `kfrc-cfg::program`（置于现有 Tier 3 crate `kfrc-cfg` 内，不再多拆薄壳 crate）的核心数据结构 `ProgramGraph`（概念 2 / Stage 5），将分散在 `cfg_backend.rs`、`inmem_lto.rs`、`cross_crate.rs`、`pipeline.rs` 中的 **18+ 个并行符号/数据集合**收敛为唯一事实源，以 `GlobalSymId` 密集表保证 100% 确定性遍历序（取代原 `pipeline.rs`/`cross_crate.rs` 的 `HashMap` 无序迭代），并严格维持核心工作区**零第三方依赖**（不引入 `bitflags` / `rayon`）。

---

## 1. 数据模型：无损 ELF 语义 + 阶段感知 `FuncStage`

**审计发现（P1）**：初版设计中 `Visibility { Private | LinkOnce | Exported | External }` 过于简化，丢掉了 ELF `STV_HIDDEN`、`LinkOnce`（discardable）与 `Weak`（root）的区别、`rust_private`（仅在 Fat LTO 才内部化）、以及 `DataObject.unnamed_address`；同时 `SymbolKind::Func(Sir)` 无法表达 Phase 2b L-IR 模块优化（`MergeFunctions`、`FastPathSplit`）与 Phase 2c `Encoded`（Safe ICF thunks、`adapters`）。

**修订后的完整模型**：

```rust
// crates/kfrc-cfg/src/program/graph.rs

/// 全局唯一符号 ID，明确区分于函数内本地 `kfrc_cfg_ir::SymbolId`
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct GlobalSymId(pub u32);

pub struct ProgramGraph {
    pub nodes: Vec<SymbolNode>,                 // 以 GlobalSymId.0 密集索引（所有模块级遍历按此确定性顺序执行！）
    pub by_name: FxHashMap<String, GlobalSymId>,
    pub roots: BitSet,                          // 外部入口 / #[no_mangle] / #[used] / InlineAsm / opaque_pins / WeakRoot
    pub opaque_pins: BitSet,                    // 非 RAM / 非 sysroot 静态库 ELF 扫描到的外部引用
}

pub struct SymbolNode {
    pub id: GlobalSymId,
    pub name: String,
    pub linkage: SymbolLinkage,                 // 精确映射 kfrc-object ELF 绑定与可见性
    pub origin: SymbolOrigin,                   // Defined | ImportedReadOnly | Synthesized
    pub flags: SymbolFlags,                     // 见下方位标志
    pub kind: SymbolKind,
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum SymbolLinkage {
    Local,                                      // STB_LOCAL
    Weak { hidden: bool, discardable: bool },   // STB_WEAK: LinkOnceODR(discardable=true) vs WeakODR(discardable=false, 入 roots)
    Global { hidden: bool },                    // STB_GLOBAL (+ STV_HIDDEN / STV_DEFAULT)
    External,                                   // 仅声明未定义（外部库/sysroot/libc）
}

/// 零第三方依赖位标志（保持整个编译器工作区零外部 crate 依赖）
#[derive(Copy, Clone, Eq, PartialEq, Default, Debug)]
pub struct SymbolFlags(pub u16);

impl SymbolFlags {
    pub const ADDR_TAKEN: u16    = 1 << 0; // vtable / 函数指针 / 数据重定位 / InlineAsm
    pub const RUST_PRIVATE: u16  = 1 << 1; // off/thin 下为 Global/Weak；仅封闭世界 Fat LTO 可内部化为 Local 或冻结
    pub const UNNAMED_ADDR: u16  = 1 << 2; // 匿名常量/vtable（.Lkfrc_*_alloc*），可安全按内容去重/回收
    pub const NO_INLINE: u16     = 1 << 3;
    pub const ALWAYS_INLINE: u16 = 1 << 4;
    pub const HINT_INLINE: u16   = 1 << 5;
    pub const COLD_PRESERVE: u16 = 1 << 6;
}

pub enum SymbolKind {
    Func(FuncNode),
    Data(DataObject),
    Runtime(RuntimeRoutineSpec),                // atomic / volatile / clmul 等按需物化桩
    Extern,
}

pub struct FuncNode {
    pub summary: Option<FunctionSummary>,
    pub target_features: TargetFeatureSet,      // 修复 1<<31 未知特征碰撞！
    pub stage: FuncStage,
}

/// 阶段感知的函数载体：贯穿全编译管线而不拆散图结构
pub enum FuncStage {
    Sir(SirFunction),                           // 阶段 1: S-IR 优化前/中
    Lir(LirFunction),                           // 阶段 2: lower_sir_to_lir 后（MergeFunctions / FastPathSplit）
    Encoded(EncodedFunction),                   // 阶段 3: x64 编码后（Safe ICF / 最终 ELF 发射）
    Adapter(EncodedFunction),                   // shell_entry / precomputed_entry 预编码桩
    Dropped,                                    // 被 GlobalDCE / ImportedReadOnly 回收，仅保留元数据
}
```

---

## 2. 唯一边遍历 `outgoing_refs` 与后端隐式外部依赖协议

`ProgramGraph::outgoing_refs(id)` 是全程序可达性、GlobalDCE、`.rodata` 活收割、`freeze_unwritten_statics` 与 Safe ICF 描述符保护的**唯一边源**，按 `SymbolKind` / `FuncStage` 自动分派：

| 节点形态 | 提取的出边集合 |
| :--- | :--- |
| `FuncStage::Sir` / `Lir` | `Call`、`SymbolAddr`、`TlsAddr`、`ConstData::SymbolAddress`、`InlineAsm::{SymFn, SymStatic}`，**外加后端隐式依赖提示**（见下方） |
| `FuncStage::Encoded` / `Adapter` | `EncodedFunction::references()`（直接从已编码机器码重定位精确读取） |
| `SymbolKind::Data` | `DataObject.relocations` |
| `SymbolKind::Runtime` | `RuntimeRoutineSpec` 内部重定位 |

**后端隐式 / 晚阶段合成引用契约（审计补全）**：
以下符号在初始 S-IR 阶段尚未显式出现在 `Opcode::Call` 中，必须按两个时机分别兜底：
1. **S-IR 预扫保活（防止 Fat LTO / `no_std` `compiler_builtins` 误杀外部或本地依赖符号）**：
   - `Opcode::HeapAlloc` / `HeapFree` → `__rust_alloc` / `__rust_dealloc`（Stage 3 后在 L-IR 变为显式 `Call`）；
   - `Opcode::CopyBytes`（动态或 `>64B`/`>16B`）→ `memcpy`；`build.rs` 与 `loops/idiom.rs` 合成 `memset`；`scalar_ext::run_slice_cmp` 合成 **`memcmp` / `bcmp`**（原计划漏列！）；
   - `Opcode::FloatIntrinsic` / `Float Rem` → `floorf`/`floor`/`ceilf`/`ceil`/`truncf`/`trunc`/`roundf`/`round`/`rintf`/`rint`/`fmaf`/`fma`/`fmodf`/`fmod`；
   - 128-bit `Div`/`Rem` → `__udivti3`/`__umodti3`/`__divti3`/`__modti3`；
2. **Encoded 阶段按需物化**：
   - `SymbolKind::Runtime(spec)`（原子/volatile/clmul 桩）仅在所有活函数进入 `FuncStage::Encoded` 后，根据 `EncodedFunction::references()` 实测引用按需物化，未引用的（已在 `isel` 折叠）零生成。

---

## 3. 多波次 BSP 并行编排与增量合成符号协议（完整还原真实管线）

**审计发现（P1）**：
1. 真实管线（[pipeline.rs:325-565](../../../crates/kfrc-cfg/src/pipeline.rs#L325-L565)）在 S-IR 阶段并非单一并行波，而是包含 `pre_opt_fast`、**Phase 1.5 分层自底向上 CGSCC 预内联**（含 `compute_module_fnattrs`）以及 **Phase 1.75 串行全程序优化**（`freeze_unwritten_statics` → `devirt` → `ipcp` + 二次 `devirt` → `argfacts`）；
2. `switch_lut` 运行在并行 `ParExecutor::par_map`（基于 `std::thread::scope`，零第三方依赖）内，绝不能直接持有 `&mut ProgramGraph`；而 `merge_parameterized_functions`（`.Lkfrc_mdesc_*` + `__kfrc_merged_*`）、`run_module_fastpath`（`<sym>.slow`）和 Safe ICF（tail-jmp thunks）则运行在并行波次之间的串行汇合点。

因此 `ProgramGraph` 遵循严格的 **多波次 BSP（Bulk Synchronous Parallel）更新协议**：

```mermaid
sequenceDiagram
    participant PG as ProgramGraph (串行所有权)
    participant PAR as ParExecutor::par_map (只读图视图)

    Note over PG: Wave 0: 组装 off/thin/fat/fat_lazy 图 → verify_program_graph
    PG->>PAR: Wave 1a (Pre-Opt): Early-SROA + 紧上限 TinyUnroll + 轻量规范化
    PAR-->>PG: 返回更新后的 SirFunction + FunctionSummary
    Note over PG: Wave 1b (Levelized Bottom-Up CGSCC): 按 Tarjan SCC 拓扑层级多轮 par_map 预内联 → compute_module_fnattrs
    Note over PG: Serial 1c (全程序 S-IR 优化):<br/>1. freeze_unwritten_statics (等原子包装已展开)<br/>2. devirt (含模块 .rodata) → ipcp (触发二次 devirt) → argfacts → 刷新 summary
    PG->>PAR: Wave 1d (主优化 + 降级, LPT 调度): CopyingPhase + Post-Inline SROA + LoopOpt + lower_sir_to_lir
    PAR-->>PG: 返回 (GlobalSymId, LirFunction, Vec<SynthesizedData /* .Lkfrc_lut_* */>)
    Note over PG: 串行合入: graph.commit_lowered_wave(...) + 注册 .Lkfrc_lut_* + 释放 S-IR
    Note over PG: Serial 2a (L-IR 模块优化):<br/>1. merge_parameterized_functions → graph.apply_merge_group(...)<br/>2. run_module_fastpath → graph.add_split_slowpath(...)<br/>3. 活 .rodata 传递闭包收割
    PG->>PAR: Wave 2b (Codegen, LPT 调度): 派发活 LirFunction 集合
    PAR-->>PG: 返回 (GlobalSymId, EncodedFunction)
    Note over PG: 串行合入 + Safe ICF: graph.apply_icf_redirects(...)<br/>按需物化 surviving RuntimeRoutineSpec<br/>最终 verify_program_graph → kfrc-object ELF 发射
```

---

## 4. 统一跨 Crate 模式（`off` / `thin` / `fat` / `fat_lazy`）

4 种编译模式在主优化管线开始后**代码路径 100% 相同**，唯一区别仅在于 `kfrc-cfg::program::assemble` 如何构造初始 `ProgramGraph`：

| 模式 | `ProgramGraph` 初始组装规则 |
| :--- | :--- |
| **`off`** | 仅装入当前 crate 的 `Defined` 节点；跨 CGU 局部共享提升为 `Weak { hidden: true, discardable: false }` |
| **`thin`** | 当前 crate `Defined` ∪ 上游全量 `FunctionSummary` ∪ 2-hop 小热函数体（标 `Origin::ImportedReadOnly`，仅用于内联、不降级不发射）∪ 只读 `.rodata` DAG（`<=1024B/4096B`）∪ 最多 4 个 `<=80` 指令的非取址小辅助副本（`Linkage::Local`） |
| **`fat`** | `reachable_closure(roots ∪ opaque_pins, local ∪ all static rlib deps)` → 确定性 `LinkOnce` 去重（local > Global > Weak，按 `(crate_id, crate_name)` 破平）→ 仅克隆活依赖 → 对非 `roots`、非 `opaque_pins`、非 `asm` 的 `RUST_PRIVATE` 节点降为 `Linkage::Local` → 触发 `freeze_unwritten_statics` |
| **`fat_lazy`** | 上游纯 `rlib` 发布 `InMemCrateUnit { is_deferred_stub: true }` + 1B `ret` stub `.o`；下游可执行文件同 `fat` 组装；若因动态库/bitcode 退回 `thin`，`materialize_deferred_unit` 补编 `.rcgu.o`（**顺手修复既有不一致**：`merged_helpers` 统一使用 `Linkage::Local` 而非 `Global { hidden: true }`） |

---

## 5. `verify_program_graph` 闭环门禁

在 Wave 0 组装后、L-IR 模块优化后、以及最终 ELF 发射前各执行一次 O(V+E) 校验：
1. 所有 `GlobalSymId` 引用目标存在于 `nodes` 且无悬空索引；
2. 任意活节点（`FuncStage != Dropped` 或活 `Data`）经 `outgoing_refs` 指向的本地定义符号必须同样存活（杜绝 `MergeFunctions` / `switch_lut` / `FastPathSplit` 遗漏数据对象或把 `.Lkfrc_mdesc_*` 误删）；
3. 所有 `Linkage::Local` 节点不出现重名冲突；所有 `FuncStage::Sir` 在进入 Wave 2 前必须已全部转为 `Lir` / `Dropped`。
