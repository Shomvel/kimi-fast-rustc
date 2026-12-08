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
    pub target_features: TargetFeatureSet,      // 直接派生自 rustc 真实有效特征集（根治 vpclmulqdq->AVX512F 误蕴含与 1<<31 碰撞！）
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
    Note over PG: 串行合入 + Safe ICF: graph.apply_icf_redirects(...)<br/>按需物化 surviving RuntimeRoutineSpec<br/>全模式统一分片 → 扫最终各片重定位 → 跨片局部符号同片放置或提升为 Hidden Global/Weak<br/>→ 按对象 ELF 封闭性校验 (verify_program_graph) → kfrc-object ELF 发射
```

---

## 4. 统一跨 Crate 模式（`off` / `thin` / `fat` / `fat_lazy`）

4 种编译模式在主优化管线开始后**代码路径 100% 相同**，唯一区别仅在于 `kfrc-cfg::program::assemble` 如何构造初始 `ProgramGraph`：

| 模式 | `ProgramGraph` 初始组装与收口规则（含 4 项 P0 审查修正） |
| :--- | :--- |
| **`off`** | 仅装入当前 crate 的 `Defined` 节点；**跨对象符号绑定提升统一后移至最终分片之后执行**（见下方“全模式统一分片后提升协议”，杜绝漏掉晚阶段合成的 `.Lkfrc_lut_*` / `.Lkfrc_mdesc_*` / `<sym>.slow` / ICF thunk） |
| **`thin`** | 当前 crate `Defined` ∪ 上游全量 `FunctionSummary` ∪ 2-hop 小热函数体（标 `Origin::ImportedReadOnly`，仅用于内联、不降级不发射）∪ **严格地址身份守卫的 `.rodata` DAG**（P0 审查修复：基线 [cross_crate.rs:146-166](../../../crates/kfrc-cfg/src/cross_crate.rs#L146-L166) 仅查 `!writable && !thread_local` 与大小，忽略了 [kfrc-body/src/body.rs:143-152](../../../crates/kfrc-body/src/body.rs#L143-L152) 的 `DataObject.unnamed_address`，已实证会导致上游与下游返回同一具名 `Local` 静态量的不同地址！新规则必须逐个检查传递闭包中每个局部对象：**仅当 `unnamed_address && !writable && !thread_local` 且在 `<=1024B/4096B` 预算内才允许随体复制**；凡 `!unnamed_address` 的地址敏感静态量必须保留指向原定义的可链接引用，若原定义不可外部引用则拒绝导入该 callee）∪ 最多 4 个 `<=80` 指令的非取址小辅助副本（`Linkage::Local`） |
| **`fat`** | `reachable_closure(roots ∪ opaque_pins, local ∪ all static rlib deps)` → **严格遵循 ELF 强弱语义的确定性符号决议**（P0 审查修复：废除 [cross_crate.rs:480-521](../../../crates/kfrc-cfg/src/cross_crate.rs#L480-L521) 的“本 crate 无条件优先”规则——否则主 crate `Weak` `hook() -> 1` 会错误盖过已参与链接的依赖强符号 `Global` `hook() -> 2`！正确规则：**① 先按输入单元隔离真正的 `STB_LOCAL`**，永不与外部符号碰撞；**② 在所有参与链接的外部定义中按 ELF 规则决议：`Global`（强符号）严格胜过 `Weak`（弱符号），重复强定义直接报链接冲突错误，合并 COMDAT/`LinkOnceODR` 组**；**③ 确定性序 `(crate_id, crate_name, unit_index)` 仅用于打破合法平局如 `Weak` vs `Weak` / `LinkOnceODR`**）→ 仅克隆活依赖 → 对非 `roots`、非 `opaque_pins`、非 `asm` 的 `RUST_PRIVATE` 节点降为 `Linkage::Local` → 触发 `freeze_unwritten_statics` |
| **`fat_lazy`** | **跨进程重启与 RAM 缓存淘汰安全契约（P0 审查修复）**：基线 [inmem_lto.rs:348-365](../../../crates/rustc_codegen_kfrc/src/inmem_lto.rs#L348-L365) 落盘 stub 仅含标记与 1B `ret`，真实 IR 仅存在 512 项上限的进程内缓存（[inmem_lto.rs:71-81](../../../crates/rustc_codegen_kfrc/src/inmem_lto.rs#L71-L81)），当 `kfrc-server` 重启或缓存被淘汰后复用 Cargo 上游 `.rlib` 时，[inmem_lto.rs:275-303](../../../crates/rustc_codegen_kfrc/src/inmem_lto.rs#L275-L303) 与 [cfg_backend.rs:800-806](../../../crates/rustc_codegen_kfrc/src/cfg_backend.rs#L800-L806) 无法补编已不在 RAM 的 unit，导致非内联依赖函数落到未定义/1B `ret` stub！**新契约二选一（默认采用方案 A，若启用方案 B 必须强制防漏）**：<br>• **方案 A（可缓存自包含 `.rlib`，推荐）**：向可缓存 `.rlib` 的 stub 成员嵌入可恢复的压缩序列化 IR（或真实目标代码），使任意新 server 进程或缓存淘汰后的下游链接均能直接从磁盘恢复并补编 `.rcgu.o`；<br>• **方案 B（严格单会话 stub + 失效强检）**：在 stub `.o` 写入 `(server_session_nonce, unit_digest)`，下游链接发现任何 stub 对应的 unit 不在当前 RAM 缓存时**立即识别失效 stub 并触发上游重建或 fail-fast 报错**，严禁静默链接 1B `ret` stub；<br>同时顺手修复既有不一致：`materialize_deferred_unit` 中的 `merged_helpers` 统一使用 `Linkage::Local`（再交由下方最终分片后提升协议处理） |

### 4.1 全模式统一的分片后跨对象提升协议（P0 审查补全）

基线 [cfg_backend.rs:975-985, 1009-1083](../../../crates/rustc_codegen_kfrc/src/cfg_backend.rs#L975-L985) 在确认存活函数数目（例如 `> 2,000`）后才将结果切分为多个 `.o` 分片，随后扫描最终代码与数据重定位提升跨片局部符号。若仅在 `off` 的 Wave 0 提前做跨 CGU 提升，会遗漏晚阶段新合成的局部符号（`.Lkfrc_lut_*`、`.Lkfrc_mdesc_*`、`<sym>.slow`、ICF thunk），导致图级校验通过但多 `.o` 链接报 `undefined reference`。

因此 **`off` / `thin` / `fat` / `fat_lazy` 四种模式在 Wave 2c（Safe ICF 与 Runtime 桩物化之后）共用同一最终发射序列**：
1. **最终对象分片（Object Sharding）**：依据最终存活函数与数据规模决定是否多片输出及各符号所属 shard；
2. **按片扫描最终代码与数据重定位**：遍历每个 shard 的 `EncodedFunction::references()` 与 `DataObject.relocations`；
3. **跨片局部符号处理**：若 shard B 引用了 shard A 中的 `Linkage::Local` 符号（含晚阶段 `.Lkfrc_lut_*` / `.Lkfrc_mdesc_*` / `<sym>.slow` / ICF thunk），优先将其与唯一引用者**同片放置**；无法同片时统一提升为 **`Global { hidden: true }`**（或等价 `Weak { hidden: true, discardable: false }`）并赋予全局唯一修饰名；
4. **按对象 ELF 封闭性校验**：进入 `kfrc-object` 发射前逐 shard 验证无任何跨片指向 `STB_LOCAL` 的重定位。

---

## 5. `verify_program_graph` 闭环门禁

在 Wave 0 组装后、L-IR 模块优化后、以及最终对象分片后的 ELF 发射前各执行一次 O(V+E) 校验：
1. 所有 `GlobalSymId` 引用目标存在于 `nodes` 且无悬空索引；
2. 任意活节点（`FuncStage != Dropped` 或活 `Data`）经 `outgoing_refs` 指向的本地定义符号必须同样存活（杜绝 `MergeFunctions` / `switch_lut` / `FastPathSplit` 遗漏数据对象或把 `.Lkfrc_mdesc_*` 误删）；
3. 所有 `Linkage::Local` 节点在同一输出 shard 内不出现重名冲突；所有 `FuncStage::Sir` 在进入 Wave 2 前必须已全部转为 `Lir` / `Dropped`；
4. **按对象分片 ELF 封闭性（发射前必检）**：任意输出 `.o` shard 的代码/数据重定位绝不引用其他 shard 的 `Linkage::Local` 符号，且每个被 `thin` 复制的本地 `.rodata` 对象均满足 `unnamed_address && !writable && !thread_local`。
