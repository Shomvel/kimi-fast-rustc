# `cfg v2` 全程序图 `ProgramGraph` 规范

本文档细化 `kfrc-cfg::program`（置于现有 Tier 3 crate `kfrc-cfg` 内，不再多拆薄壳 crate）的核心数据结构 `ProgramGraph`（概念 2 / Stage 5），将分散在 `cfg_backend.rs`、`inmem_lto.rs`、`cross_crate.rs`、`pipeline.rs` 中的 **18+ 个并行符号/数据集合**收敛为唯一事实源（并淘汰 `cross_crate.rs:44` 重复的 `CrossCrateBinding` 枚举），以 `GlobalSymId` 密集表保证 100% 确定性遍历序（取代原 `pipeline.rs`/`cross_crate.rs` 的 `HashMap` 无序迭代），并严格维持**核心 6 个编译器 crate（`kfrc-body` + `kfrc-cfg-*`）零第三方依赖**（不引入 `bitflags` / `rayon`；仅外围 ELF 发射 crate `kfrc-object` 保留 `object = "0.36"`）。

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

/// 零第三方依赖位标志（保持核心 6 个编译器 crate 零外部依赖）
#[derive(Copy, Clone, Eq, PartialEq, Default, Debug)]
pub struct SymbolFlags(pub u16);

impl SymbolFlags {
    pub const ADDR_TAKEN: u16     = 1 << 0; // vtable / 函数指针 / 数据重定位
    pub const RUST_PRIVATE: u16   = 1 << 1; // off/thin 下为 Global/Weak；仅封闭世界 Fat LTO 可内部化为 Local 或冻结
    pub const UNNAMED_ADDR: u16   = 1 << 2; // 匿名常量/vtable（.Lkfrc_*_alloc*），可安全按内容去重/回收
    pub const NO_INLINE: u16      = 1 << 3;
    pub const ALWAYS_INLINE: u16  = 1 << 4;
    pub const HINT_INLINE: u16    = 1 << 5;
    pub const COLD_PRESERVE: u16  = 1 << 6;
    pub const ASM_REFERENCED: u16 = 1 << 7; // 被 Opcode::InlineAsm 或 __kfrc_x86_asm_* 引用，禁内部化与静态冻结
}

pub enum SymbolKind {
    Func(FuncNode),
    Data(DataObject),
    Runtime(RuntimeRoutineSpec),                // atomic / volatile / clmul 等按需物化桩
    Extern,
}

pub struct FuncNode {
    pub summary: Option<FunctionSummary>,
    pub target_features: TargetFeatureSet,      // 自 Stage 1 起由 FunctionData 携带，派生自修复后的 target_config(sess) + rustc 有效特征集
    pub stage: FuncStage,
}

/// 阶段感知的函数载体：贯穿全编译管线而不拆散图结构
pub enum FuncStage {
    Sir(SirFunction),                           // 阶段 1: S-IR 优化前/中
    Lir(LirFunction),                           // 阶段 2: lower_sir_to_lir 后（MergeFunctions / FastPathSplit）
    Encoded(EncodedFunction),                   // 阶段 3: x64 编码后（Safe ICF / 最终 ELF 发射）
    /// shell_entry / precomputed_entry 预编码桩（完整保留 lang_start vtable 数据对象与分片亲和性）
    Adapter {
        code: EncodedFunction,
        owned_data: Vec<DataObject>,
        shard_affinity: Option<GlobalSymId>,    // 例如 C `main` 包装器绑定到 `expected_main` 所在 shard
    },
    Dropped,                                    // 被 GlobalDCE / ImportedReadOnly 回收，仅保留元数据
}
```

> **`Function::data_objects` 唯一真值源收口（P0 决策）**：基线中有 8 个 `kfrc-cfg-opt` pass 直接读写 `func.data_objects`（`inline.rs`、`path_mem.rs`、`reduce.rs`、`devirt.rs`、`loop_ext.rs`、`loops/mod.rs`、`memcpyopt/mod.rs`、`scalar_ext.rs`），导致与模块级 `all_data` 双份漂移。Stage 5 统一将这 8 处改为借用只读 `ProgramDataView`（由 `ProgramGraph` 提供），彻底删除 `Function::data_objects` 并行副本（在 Stage 5 之前，先立即为 [forward/inline.rs:204-212](../../../crates/kfrc-cfg-opt/src/forward/inline.rs#L204-L212) 补上 `obj.unnamed_address` 守卫消除窗口期漏洞）。

---

## 2. 唯一边遍历 `outgoing_refs` 与后端隐式外部依赖协议

`ProgramGraph::outgoing_refs(id)` 是全程序可达性、GlobalDCE、`.rodata` 活收割、`freeze_unwritten_statics` 与 Safe ICF 描述符保护的**唯一边源**，按 `SymbolKind` / `FuncStage` 自动分派：

| 节点形态 | 提取的出边集合 |
| :--- | :--- |
| `FuncStage::Sir` / `Lir` | `Call`（**过滤 `__kfrc_x86_asm_*` 合成内联汇编 callee，避免被当成未定义外部符号**；同时把其 `ConstData::SymbolAddress` 实参标记为 `ASM_REFERENCED`）、`SymbolAddr`、`TlsAddr`、`ConstData::SymbolAddress`、`InlineAsm::{SymFn, SymStatic}`，**外加后端隐式依赖提示**（见下方） |
| `FuncStage::Encoded` / `Adapter` | `EncodedFunction::references()`（直接从已编码机器码重定位精确读取）与 `Adapter.owned_data` 重定位 |
| `SymbolKind::Data` | `DataObject.relocations` |
| `SymbolKind::Runtime` | `RuntimeRoutineSpec` 内部重定位 |

**后端隐式 / 晚阶段合成引用契约（审计补全）**：
以下符号在初始 S-IR 阶段尚未显式出现在 `Opcode::Call` 中，必须按两个时机分别兜底：
1. **S-IR 预扫保活（防止 Fat LTO / `no_std` `compiler_builtins` 误杀外部或本地依赖符号）**：
   - `Opcode::HeapAlloc` / `HeapFree` → `__rust_alloc` / `__rust_dealloc`（Stage 3 后在 L-IR 变为显式 `Call`）；
   - `Opcode::CopyBytes`（动态或 `>64B`/`>16B`）→ `memcpy`；`build.rs` 与 `loops/idiom.rs` 合成 `memset`（注：`scalar_ext::run_slice_cmp` 仅匹配已存在的 `Call("memcmp"|"bcmp")` 前置快路径，不新合成符号）；
   - `Opcode::FloatIntrinsic` / `Float Rem` → `floorf`/`floor`/`ceilf`/`ceil`/`truncf`/`trunc`/`roundf`/`round`/`rintf`/`rint`/`fmaf`/`fma`/`fmodf`/`fmod`；
   - 128-bit `Div`/`Rem` → `__udivti3`/`__umodti3`/`__divti3`/`__modti3`；
2. **Encoded 阶段按需物化与晚阶段重定位捕获**：
   - `SymbolKind::Runtime(spec)`（原子/volatile/clmul 桩）仅在所有活函数进入 `FuncStage::Encoded` 后，根据 `EncodedFunction::references()` 实测引用按需物化，未引用的（已在 `isel` 折叠）零生成；
   - `Opcode::InlineAsm` 模板字面量中直接书写的符号（含 [inline_asm_encode.rs:628-640](../../../crates/kfrc-cfg-x64/src/inline_asm_encode.rs#L628-L640) 解析出的 `R_X86_64_TLSGD` / `__tls_get_addr`）在 Wave 2b 汇编完成后才出现在 `EncodedFunction::references()` 中，由 Wave 2c 终态扫描兜底登记（如指向本地定义则记 `ASM_REFERENCED` 防止被晚阶段误删/误合并）。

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
    Note over PG: 串行合入 + Safe ICF (唯一 ICF 真值源; 禁用 kfrc-object 无条件 ICF!):<br/>graph.apply_icf_redirects(...) → 按需物化 surviving RuntimeRoutineSpec<br/>→ 全模式统一分片 → 扫最终各片重定位 → 跨片局部符号同片放置或提升+改名重写重定位<br/>→ 按对象 ELF 封闭性校验 (verify_program_graph) → kfrc-object ELF 发射
```

> **消除双重 ICF 破坏函数指针身份（P0 审查发现！）**：基线 [kfrc-object/src/lib.rs:73-170](../../../crates/kfrc-object/src/lib.rs#L73-L170) 默认开启对象级无条件 ICF（`KFRC_ICF != "0"`，不检查 `address_taken` 或 `Global`），会把 `Safe ICF`（[pipeline.rs:896-927](../../../crates/kfrc-cfg/src/pipeline.rs#L896-L927)）刻意生成的相同 5B tail-jmp thunk（`f2`/`f3 -> f1`）以及 `<=8B` 的相同地址敏感函数再次折叠到**同一节偏移**，直接毁掉 `&f2 != &f3`！**修复**：移除/停用 `kfrc-object` 内的无条件函数 ICF（仅在未来显式传入 `ObjectFunction.unnamed_address == true` 时允许合并），由 `kfrc-cfg::program::safe_icf` 作为全链路唯一 ICF 真值源，同时删除 `kfrc-object/src/lib.rs:75` 散落的 `std::env::var("KFRC_ICF")`。

---

## 4. 统一跨 Crate 模式（`off` / `thin` / `fat` / `fat_lazy`）

4 种编译模式在主优化管线开始后**代码路径 100% 相同**，唯一区别仅在于 `kfrc-cfg::program::assemble` 如何构造初始 `ProgramGraph`：

| 模式 | `ProgramGraph` 初始组装与收口规则（含 4 项 P0 审查修正） |
| :--- | :--- |
| **`off`** | 仅装入当前 crate 的 `Defined` 节点；**跨对象符号绑定提升统一后移至最终分片之后执行**（见下方“全模式统一分片后提升协议”，杜绝漏掉晚阶段合成的 `.Lkfrc_lut_*` / `.Lkfrc_mdesc_*` / `<sym>.slow` / ICF thunk） |
| **`thin`** | 当前 crate `Defined` ∪ 上游全量 `FunctionSummary` ∪ 2-hop 小热函数体（标 `Origin::ImportedReadOnly`，仅用于内联、不降级不发射）∪ **严格地址身份守卫的 `.rodata` DAG**（P0 审查修复：基线 [cross_crate.rs:146-166](../../../crates/kfrc-cfg/src/cross_crate.rs#L146-L166) 与 [forward/inline.rs:204-212](../../../crates/kfrc-cfg-opt/src/forward/inline.rs#L204-L212) 均未检查 `DataObject.unnamed_address`，会导致上游与下游返回同一具名 `Local` 静态量的不同地址！新规则在两处均逐个校验：**仅当 `unnamed_address && !writable && !thread_local` 且在 `<=1024B/4096B` 预算内才允许随体复制**；凡 `!unnamed_address` 的地址敏感静态量必须保留指向原定义的可链接引用，若原定义不可外部引用则拒绝导入该 callee）∪ 最多 4 个 `<=80` 指令的非取址小辅助副本（`Linkage::Local`） |
| **`fat`** | `reachable_closure(roots ∪ opaque_pins, local ∪ all static rlib deps)` → **① 入图前 `STB_LOCAL` 单元隔离与 Alpha-Rename 协议（P0 补全）**：由于 `ProgramGraph::by_name` 为全局扁平表且 [kfrc-object/src/lib.rs:140-153](../../../crates/kfrc-object/src/lib.rs#L140-L153) 在单 `.o` 内对任意重名符号（含两个 `STB_LOCAL`）均报 `DuplicateSymbol`，合并入图前必须先按 `(crate_id, unit_index)` 对冲突（或全部）单元局部 `STB_LOCAL` 符号做唯一 alpha-rename，并**同步重写该单元内全部 IR（`callees`/`symbols`/`consts`/`inline_asms`/`data_objects`）与 `DataObject::relocations` 的符号引用**；**② 严格遵循 ELF 强弱语义（同时覆盖 `Func` 与 `Data`，修复 [cross_crate.rs:480-522](../../../crates/kfrc-cfg/src/cross_crate.rs#L480-L522)）**：废除“本 crate 无条件优先”与 `dep_data_owner` `or_insert` 规则，在所有参与链接的外部定义中 **`Global`（强符号）严格胜过 `Weak`（弱符号）**，重复强定义报链接冲突错误，`LinkOnceODR` / 弱定义去重按确定性序 `(crate_id, crate_name, unit_index)` 打破平局（*注：`kfrc-object` 当前未发射 ELF COMDAT 节，LTO 内去重由 `ProgramGraph` 负责，最终输出仍映射为 `STB_WEAK`*）→ 仅克隆活依赖 → 对非 `roots`、非 `opaque_pins`、非 `ASM_REFERENCED` 的 `RUST_PRIVATE` 节点降为 `Linkage::Local` → 触发 `freeze_unwritten_statics` |
| **`fat_lazy`** | **跨进程重启、缓存淘汰与 `-O0` 下游物化安全契约（P0 审查修正）**：基线 [inmem_lto.rs:348-365](../../../crates/rustc_codegen_kfrc/src/inmem_lto.rs#L348-L365) 落盘 stub 仅定义标记符号 `__kfrc_inmem_deferred_{crate_id:016x}`（`SHN_UNDEF` 为空），当 `kfrc-server` 重启或 512 项 FIFO 缓存淘汰后，`scan_opaque_rlib_refs`（L581–591）返回空表且不物化任何函数，最终在链接期爆出 `undefined reference`；此外现网 [inmem_lto.rs:201](../../../crates/rustc_codegen_kfrc/src/inmem_lto.rs#L201) 在下游 `-Copt-level=0` 时直接返回 `disabled`，即便上游 `-O3` unit 就在 RAM 中也漏物化！**分步落地契约（Stage 5 默认先落地零依赖方案 B，方案 A 作为独立后续项）**：<br>• **Stage 5 默认（方案 B：严格单会话 stub + 失效强检 + 修 `-O0` 物化）**：① 在 stub `.o` 写入含 `(server_session_nonce, unit_digest)` 的标记符号；② 下游链接（含 `-Copt-level=0`！）扫描到任何 `__kfrc_inmem_deferred_*` 标记时，若对应 unit 在 RAM 中则正常物化，若缺失/nonce 不匹配则 **fail-fast 明确报错**（外层 `kfrc-server` wrapper 在拉起 Cargo 前可据此清理过期 stub 触发重建；注意 `-Zcodegen-backend` 插件自身不能触发上游 Cargo 重建）；③ 同步修复 `materialize_deferred_unit`（[inmem_lto.rs:393-476](../../../crates/rustc_codegen_kfrc/src/inmem_lto.rs#L393-L476)）丢弃 `all_data` 变更、漏加非 Local 数据/`asm_symbols` 到 `roots` 及 `merged_helpers` 统一 `Linkage::Local`；<br>• **后续独立演进（方案 A：可缓存自包含 `.rlib`）**：若需跨 `kfrc-server` 重启直接免重建复用 `.rlib`，单独设计无第三方依赖的版本化二进制 IR 序列化器（或回退发射真实 `.rcgu.o`），不作为 Stage 5 无预算隐含承诺 |

### 4.1 全模式统一的分片后跨对象提升协议（P0 审查补全）

基线 [cfg_backend.rs:975-985, 1009-1083](../../../crates/rustc_codegen_kfrc/src/cfg_backend.rs#L975-L985) 在确认存活函数数目（例如 `> 2,000`）后才将结果切分为多个 `.o` 分片，随后扫描最终代码与数据重定位提升跨片局部符号。若仅在 `off` 的 Wave 0 提前做跨 CGU 提升，会遗漏晚阶段新合成的局部符号（`.Lkfrc_lut_*`、`.Lkfrc_mdesc_*`、`<sym>.slow`、ICF thunk），导致图级校验通过但多 `.o` 链接报 `undefined reference`。

因此 **`off` / `thin` / `fat` / `fat_lazy` 四种模式在 Wave 2c（Safe ICF 与 Runtime 桩物化之后）共用同一最终发射序列**：
1. **合成符号 `crate_id` 命名防碰撞**：所有晚阶段合成局部符号（`__kfrc_merged_*` [summary.rs:2386](../../../crates/kfrc-cfg-ir/src/summary.rs#L2386)、`.Lkfrc_lut_*` [scalar_ext.rs:1114](../../../crates/kfrc-cfg-opt/src/scalar_ext.rs#L1114)、`<sym>.slow` [module_opt.rs:1657](../../../crates/kfrc-cfg-opt/src/module_opt.rs#L1657)）均嵌入当前 `crate_id` 哈希，防止跨 rlib 提升为全局隐藏符号时重名冲突；
2. **最终对象分片（Object Sharding）**：依据最终存活函数与数据规模决定是否多片输出及各符号所属 shard（尊重 `Adapter.shard_affinity` 与 `precomputed_entry` 同名冲突检查）；
3. **按片扫描最终代码与数据重定位**：遍历每个 shard 的 `EncodedFunction::references()`、`Adapter.owned_data` 与 `DataObject.relocations`；
4. **跨片局部符号处理与重定位重写**：若 shard B 引用了 shard A 中的 `Linkage::Local` 符号，优先将其与唯一引用者**同片放置**；无法同片时统一提升为 **`Global { hidden: true }`** 并赋予含 `crate_id` 的全局唯一名，**同步重写全部 shard（含 `Adapter`/`DataObject`）中指向原名的 `CodeRelocation.target` 与 `DataRelocation.target`**；
5. **按对象 ELF 封闭性校验**：进入 `kfrc-object` 发射前逐 shard 验证无任何跨片指向 `STB_LOCAL` 的重定位，且同一 shard 内零重名符号。

---

## 5. `verify_program_graph` 闭环门禁

在 Wave 0 组装后、L-IR 模块优化后、以及最终对象分片后的 ELF 发射前各执行一次 O(V+E) 校验：
1. 所有 `GlobalSymId` 引用目标存在于 `nodes` 且无悬空索引；
2. 任意活节点（`FuncStage != Dropped` 或活 `Data`）经 `outgoing_refs` 指向的本地定义符号必须同样存活（杜绝 `MergeFunctions` / `switch_lut` / `FastPathSplit` 遗漏数据对象或把 `.Lkfrc_mdesc_*` 误删）；
3. 所有 `Linkage::Local` 节点在同一输出 shard 内不出现重名冲突；所有 `FuncStage::Sir` 在进入 Wave 2 前必须已全部转为 `Lir` / `Dropped`；
4. **按对象分片 ELF 封闭性（发射前必检）**：任意输出 `.o` shard 的代码/数据重定位绝不引用其他 shard 的 `Linkage::Local` 符号，且每个被 `thin` 复制的本地 `.rodata` 对象均满足 `unnamed_address && !writable && !thread_local`。
