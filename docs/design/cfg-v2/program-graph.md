# `cfg v2` 全程序图 `ProgramGraph` 规范

本文档细化独立 crate `kfrc-cfg2-program` 的核心数据结构 `ProgramGraph`（概念 2 / Phase 1），将分散在 `cfg_backend.rs`、`inmem_lto.rs`、`cross_crate.rs`、`pipeline.rs` 中的 **18+ 个并行符号/数据集合**收敛为唯一事实源，并补全代码库审计发现的 ELF 可见性、阶段演进、并发合成与后端隐式引用缺口。

---

## 1. 数据模型：无损 ELF 语义 + 阶段感知 `FuncStage`

**审计发现（P1）**：初版设计中 `Visibility { Private | LinkOnce | Exported | External }` 过于简化，丢掉了 ELF `STV_HIDDEN`、`LinkOnce`（discardable）与 `Weak`（root）的区别、`rust_private`（仅在 Fat LTO 才内部化）、以及 `DataObject.unnamed_address`；同时 `SymbolKind::Func(Sir)` 无法表达 Phase 2b L-IR 模块优化（`MergeFunctions`、`FastPathSplit`）与 Phase 2c `Encoded`（Safe ICF thunks、`adapters`）。

**修订后的完整模型**：

```rust
// crates/kfrc-cfg2-program/src/graph.rs

/// 全局唯一符号 ID，明确区分于函数内本地 `kfrc_cfg2_ir::SymbolId`
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct GlobalSymId(pub u32);

pub struct ProgramGraph {
    pub nodes: Vec<SymbolNode>,                 // 以 GlobalSymId.0 密集索引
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

bitflags::bitflags! {
    pub struct SymbolFlags: u16 {
        const ADDR_TAKEN       = 1 << 0; // vtable / 函数指针 / 数据重定位 / InlineAsm
        const RUST_PRIVATE     = 1 << 1; // off/thin 下为 Global/Weak；仅封闭世界 Fat LTO 可内部化为 Local 或冻结
        const UNNAMED_ADDR     = 1 << 2; // 匿名常量/vtable（.Lkfrc_*_alloc*），可安全按内容去重/回收
        const NO_INLINE        = 1 << 3;
        const ALWAYS_INLINE    = 1 << 4;
        const HINT_INLINE      = 1 << 5;
        const COLD_PRESERVE    = 1 << 6;
    }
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
1. **S-IR 预扫保活（防止 Fat LTO 误杀外部/运行时依赖）**：
   - `Opcode::HeapAlloc` / `HeapFree` → `__rust_alloc` / `__rust_dealloc`（Phase 2c 后在 L-IR 变为显式 `Call`）；
   - `Opcode::CopyBytes`（动态或 `>64B`/`>16B`）→ `memcpy`；`loops/idiom.rs` 合成 `memset`；
   - `Opcode::FloatIntrinsic` / `Float Rem` → `floorf`/`floor`/`ceilf`/`ceil`/`truncf`/`trunc`/`roundf`/`round`/`rintf`/`rint`/`fmaf`/`fma`/`fmodf`/`fmod`；
   - 128-bit `Div`/`Rem` → `__udivti3`/`__umodti3`/`__divti3`/`__modti3`；
2. **Encoded 阶段按需物化**：
   - `SymbolKind::Runtime(spec)`（原子/volatile/clmul 桩）仅在所有活函数进入 `FuncStage::Encoded` 后，根据 `EncodedFunction::references()` 实测引用按需物化，未引用的（已在 `isel` 折叠）零生成。

---

## 3. 并行波次与增量合成符号协议（解决 `par_map` 并发冲突）

**审计发现（P1）**：`switch_lut` 运行在并行 `exec.par_map` 内，绝不能直接持有 `&mut ProgramGraph`；而 `merge_parameterized_functions`（`.Lkfrc_mdesc_*` + `__kfrc_merged_*`）、`run_module_fastpath`（`<sym>.slow`）和 Safe ICF（tail-jmp thunks）则运行在并行波次之间的串行汇合点。

因此 `ProgramGraph` 遵循严格的 **BSP（Bulk Synchronous Parallel）波次更新协议**：

```mermaid
sequenceDiagram
    participant PG as ProgramGraph (串行所有权)
    participant PAR as Rayon 并行波次 (只读图视图)

    Note over PG: Wave 0: 组装 off/thin/fat/fat_lazy 图 → verify_program_graph
    PG->>PAR: Wave 1 (S-IR): 派发可优化 SirFunction 集合
    PAR-->>PG: 返回 (GlobalSymId, LirFunction, Vec<SynthesizedData /* .Lkfrc_lut_* */>)
    Note over PG: 串行合入: graph.commit_lowered_wave(...) + 注册 .Lkfrc_lut_*
    Note over PG: 串行 L-IR 模块优化:<br/>1. merge_parameterized_functions → graph.apply_merge_group(...)<br/>2. run_module_fastpath → graph.add_split_slowpath(...)
    PG->>PAR: Wave 2 (Codegen): 派发活 LirFunction 集合
    PAR-->>PG: 返回 (GlobalSymId, EncodedFunction)
    Note over PG: 串行合入 + Safe ICF: graph.apply_icf_redirects(...)<br/>按需物化 surviving RuntimeRoutineSpec<br/>最终 verify_program_graph → kfrc-object ELF 发射
```

---

## 4. 统一跨 Crate 模式（`off` / `thin` / `fat` / `fat_lazy`）

4 种编译模式在主优化管线开始后**代码路径 100% 相同**，唯一区别仅在于 `kfrc-cfg2-program::assemble` 如何构造初始 `ProgramGraph`：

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
