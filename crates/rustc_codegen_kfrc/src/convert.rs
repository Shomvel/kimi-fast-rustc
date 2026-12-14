//! rustc MIR → kfrc Typed Body (seam 2 of `docs/plan/poc/architecture.md`).
//!
//! The MIR of a mono item is monomorphized and translated one-to-one into
//! the Body contract: blocks keep their indices, places keep their
//! projections, and call targets are resolved to concrete instances whose
//! linker symbols and `PassMode`s come from rustc (so mixed linking with
//! rustc-compiled std is ABI-correct). Types are recorded with rustc's
//! layouts into the Body's `RecordedTypes`; `kfrc-cfg` never sees `Ty<'tcx>`.
//!
//! This converter is throwaway PoC code: what it cannot express is a gap in
//! the Body contract, recorded rather than worked around.

use kfrc_body::fx_hash::HashMap;

use crate::constants::ConstantCx;
use kfrc_body::{
    AggregateKind, Body, BodyBuilder, CalleeHints, FunctionAbi, LocalDecl, LocalId, Mutability,
    Operand, Place, RecordedTypes, Rvalue, StatementKind, Terminator, TyId,
};
use rustc_middle::mir;
use rustc_middle::ty::{self, Instance, Ty, TyCtxt, TypeVisitableExt, TypingEnv};

mod asm_x86;
mod calls;
mod casts;
mod intrinsics;
mod places;
mod rvalues;
mod statements;
mod terminators;
mod trait_object;
mod types;
mod unsize;
mod unsize_adt;

/// Crate-lifetime cache shared across all `convert_instance_with_cache` calls in a CGU/crate.
/// Eliminates redundant `tcx.layout_of`, `enum_description`, `inhabited_predicate`,
/// `tcx.symbol_name`, `fn_abi_of_instance`, and `codegen_fn_attrs` queries across functions.
pub struct ExtractCache<'tcx> {
    pub(in crate::convert) ty_records: HashMap<Ty<'tcx>, types::CachedTyRecord<'tcx>>,
    pub(in crate::convert) instances: HashMap<Instance<'tcx>, CachedInstanceMeta>,
    /// Single crate-wide `RecordedTypes` accumulated across all functions when using
    /// `convert_instance_shared_types`, then frozen into one `Arc<RecordedTypes>`!
    pub(crate) shared_types: RecordedTypes,
    pub(crate) shared_ty_ids: HashMap<Ty<'tcx>, TyId>,
}

impl<'tcx> Default for ExtractCache<'tcx> {
    fn default() -> Self {
        Self {
            ty_records: HashMap::default(),
            instances: HashMap::default(),
            shared_types: RecordedTypes::new(),
            shared_ty_ids: HashMap::default(),
        }
    }
}

impl<'tcx> ExtractCache<'tcx> {
    pub(crate) fn take_shared_types(&mut self) -> RecordedTypes {
        self.shared_ty_ids.clear();
        std::mem::take(&mut self.shared_types)
    }
}

#[derive(Clone)]
pub(super) struct CachedInstanceMeta {
    pub(super) symbol: String,
    pub(super) abi: FunctionAbi,
    pub(super) hints: CalleeHints,
}

impl<'tcx> ExtractCache<'tcx> {
    pub(super) fn instance_meta(
        &mut self,
        tcx: TyCtxt<'tcx>,
        instance: Instance<'tcx>,
    ) -> Result<&CachedInstanceMeta, String> {
        if !self.instances.contains_key(&instance) {
            let symbol = tcx.symbol_name(instance).name.to_string();
            let abi = crate::abi::instance_abi(tcx, instance)?;
            let hints = crate::abi::instance_callee_hints(tcx, instance, None);
            self.instances.insert(
                instance,
                CachedInstanceMeta {
                    symbol,
                    abi,
                    hints,
                },
            );
        }
        Ok(&self.instances[&instance])
    }
}

pub fn convert_instance<'tcx>(tcx: TyCtxt<'tcx>, instance: Instance<'tcx>) -> Result<Body, String> {
    let cache = std::rc::Rc::new(std::cell::RefCell::new(ExtractCache::default()));
    let symbol = tcx.symbol_name(instance).name.to_string();
    let is_cold = crate::abi::instance_is_cold(tcx, instance);
    convert_instance_with_cache(tcx, &cache, instance, symbol, is_cold)
}

pub fn convert_instance_with_cache<'tcx>(
    tcx: TyCtxt<'tcx>,
    cache: &std::rc::Rc<std::cell::RefCell<ExtractCache<'tcx>>>,
    instance: Instance<'tcx>,
    symbol: String,
    is_cold: bool,
) -> Result<Body, String> {
    convert_instance_inner(tcx, cache, instance, symbol, is_cold, false)
}

/// Convert an instance into a `Body` while accumulating all types into `cache.shared_types`
/// (leaving `body.types` empty so the caller freezes one `Arc<RecordedTypes>` after extract).
pub fn convert_instance_shared_types<'tcx>(
    tcx: TyCtxt<'tcx>,
    cache: &std::rc::Rc<std::cell::RefCell<ExtractCache<'tcx>>>,
    instance: Instance<'tcx>,
    symbol: String,
    is_cold: bool,
) -> Result<Body, String> {
    convert_instance_inner(tcx, cache, instance, symbol, is_cold, true)
}

fn convert_instance_inner<'tcx>(
    tcx: TyCtxt<'tcx>,
    cache: &std::rc::Rc<std::cell::RefCell<ExtractCache<'tcx>>>,
    instance: Instance<'tcx>,
    symbol: String,
    is_cold: bool,
    use_shared_types: bool,
) -> Result<Body, String> {
    let mir = tcx.instance_mir(instance.def);
    let abi = {
        let mut c = cache.borrow_mut();
        if let Some(cached) = c.instances.get(&instance) {
            cached.abi.clone()
        } else {
            let abi = crate::abi::instance_abi(tcx, instance)?;
            let hints = crate::abi::instance_callee_hints(tcx, instance, None);
            c.instances.insert(
                instance,
                CachedInstanceMeta {
                    symbol: symbol.clone(),
                    abi: abi.clone(),
                    hints,
                },
            );
            abi
        }
    };
    let definition = crate::abi::definition_args(tcx, instance, mir)?;
    let (init_types, init_ty_ids) = if use_shared_types {
        let mut c = cache.borrow_mut();
        (
            std::mem::take(&mut c.shared_types),
            std::mem::take(&mut c.shared_ty_ids),
        )
    } else {
        (RecordedTypes::new(), HashMap::default())
    };
    let mut converter = Converter {
        tcx,
        cache: std::rc::Rc::clone(cache),
        instance,
        types: init_ty_ids,
        constants: ConstantCx::new(tcx, symbol.clone()),
        caller_location: None,
        local_map: HashMap::default(),
        pending_blocks: Vec::new(),
        original_blocks: mir.basic_blocks.len(),
        current_block: kfrc_body::BlockId(0),
        builder: BodyBuilder::new(symbol, abi, init_types),
    };
    converter.builder.set_cold(is_cold);
    // Wave 3-B: Record exact `(elem_ty, elem_needs_drop)` on monomorphized `RawVec<T>` /
    // `Vec<T>` / `String` methods so inlining type-erased `RawVecInner` helpers refines
    // their conservative `GrowableBuf` `elem_needs_drop = true` with the caller's `T::needs_drop`.
    {
        let enclosing_path = tcx.def_path_str(instance.def_id());
        if (enclosing_path.contains("alloc::vec::")
            || enclosing_path.contains("alloc::raw_vec::")
            || enclosing_path.contains("alloc::string::"))
            && !enclosing_path.contains("RawVecInner")
        {
            let mut extract_container_elem = |mut t: Ty<'tcx>| -> Option<Ty<'tcx>> {
                t = converter.monomorphize(t);
                for _ in 0..3 {
                    match *t.kind() {
                        ty::Ref(_, inner, _) => t = inner,
                        ty::Adt(adt_def, adt_args) => {
                            let p = tcx.def_path_str(adt_def.did());
                            if p == "alloc::string::String" {
                                return Some(tcx.types.u8);
                            }
                            if p == "alloc::vec::Vec" || p == "alloc::raw_vec::RawVec" {
                                return adt_args.types().next();
                            }
                            if p == "core::result::Result" || p == "core::option::Option" {
                                if let Some(inner) = adt_args.types().next() {
                                    t = inner;
                                    continue;
                                }
                            }
                            return None;
                        }
                        _ => return None,
                    }
                }
                None
            };
            let mut elem_ty_opt = extract_container_elem(mir.local_decls[mir::RETURN_PLACE].ty);
            if elem_ty_opt.is_none()
                && let Some(arg0) = mir.local_decls.get(mir::Local::from_usize(1))
            {
                elem_ty_opt = extract_container_elem(arg0.ty);
            }
            if let Some(et) = elem_ty_opt {
                let needs_drop = et.needs_drop(tcx, TypingEnv::fully_monomorphized());
                let tid = converter.ty(et);
                converter.builder.set_container_elem_info(Some((tid, needs_drop)));
            }
        }
    }
    let ret_ty = converter.ty(converter.monomorphize(mir.local_decls[mir::RETURN_PLACE].ty));
    let ret = converter.builder.add_local(LocalDecl {
        ty: ret_ty,
        mutability: Mutability::Mut,
        name: None,
    });
    converter.local_map.insert(mir::RETURN_PLACE, ret);
    let mut spread_parts = Vec::new();
    for part in &definition.parts {
        let ty = converter.ty(part.ty);
        let local = converter.builder.add_local(LocalDecl {
            ty,
            mutability: Mutability::Mut,
            name: None,
        });
        match (part.local, part.field) {
            (Some(mir_local), None) => {
                converter.local_map.insert(mir_local, local);
            }
            (Some(_), Some(field)) => spread_parts.push((field, local)),
            (None, _) => converter.caller_location = Some(local),
        }
    }
    converter.builder.set_arg_count(definition.parts.len());
    // Fast-path AVX2 stdarch wrappers themselves into single `Rvalue::SimdWide` bodies so
    // non-AVX2 `#[inline(always)]` callers (`httparse`, `aho-corasick`, `ppv-lite86`) can keep
    // legal calls standalone while still inlining to single AVX2 instructions in AVX2 callers!
    if matches!(
            tcx.crate_name(instance.def_id().krate).as_str(),
            "core" | "std" | "core_arch"
        )
        && let Some(item_name) = tcx.opt_item_name(instance.def_id())
        && tcx.def_path_str(instance.def_id()).contains("arch::")
        && definition.spread_local.is_none()
        && matches!(definition.parts.len(), 1 | 2)
    {
        let imm8_const = || {
            instance
                .args
                .first()
                .and_then(|a| a.as_const())
                .and_then(|c| converter.monomorphize(c).try_to_leaf())
                .and_then(|s| u8::try_from(s.to_bits_unchecked()).ok())
        };
        let arg0 = Operand::Copy(Place::local(LocalId(1)));
        let rval_opt = if definition.parts.len() == 1 {
            let op_128 = match item_name.as_str() {
                "_mm_shuffle_epi32" => imm8_const().map(kfrc_body::Simd128Op::Pshufd),
                "_mm_bslli_si128" | "_mm_slli_si128" => {
                    imm8_const().map(kfrc_body::Simd128Op::Pslldq)
                }
                "_mm_bsrli_si128" | "_mm_srli_si128" => {
                    imm8_const().map(kfrc_body::Simd128Op::Psrldq)
                }
                "_mm_srli_epi16" => imm8_const().map(kfrc_body::Simd128Op::ShrU16Imm),
                "_mm_slli_epi16" => imm8_const().map(kfrc_body::Simd128Op::Shl16Imm),
                "_mm_srli_epi32" => imm8_const().map(kfrc_body::Simd128Op::ShrU32Imm),
                "_mm_slli_epi32" => imm8_const().map(kfrc_body::Simd128Op::Shl32Imm),
                "_mm_srli_epi64" => imm8_const().map(kfrc_body::Simd128Op::ShrU64Imm),
                "_mm_slli_epi64" => imm8_const().map(kfrc_body::Simd128Op::Shl64Imm),
                _ => None,
            };
            if let Some(op) = op_128 {
                Some(Rvalue::Simd128(op, vec![arg0]))
            } else if converter.cfg_supports_simd_wide(256) {
                let op = match item_name.as_str() {
                    "_mm256_set1_epi8" => Some(kfrc_body::Simd128Op::Splat8),
                    "_mm256_srli_epi16" => imm8_const().map(kfrc_body::Simd128Op::ShrU16Imm),
                    "_mm256_slli_epi16" => imm8_const().map(kfrc_body::Simd128Op::Shl16Imm),
                    "_mm256_srli_epi32" => imm8_const().map(kfrc_body::Simd128Op::ShrU32Imm),
                    "_mm256_slli_epi32" => imm8_const().map(kfrc_body::Simd128Op::Shl32Imm),
                    "_mm256_srli_epi64" => imm8_const().map(kfrc_body::Simd128Op::ShrU64Imm),
                    "_mm256_slli_epi64" => imm8_const().map(kfrc_body::Simd128Op::Shl64Imm),
                    "_mm256_shuffle_epi32" => imm8_const().map(kfrc_body::Simd128Op::Pshufd),
                    "_mm256_bslli_epi128" | "_mm256_slli_si256" => {
                        imm8_const().map(kfrc_body::Simd128Op::Pslldq)
                    }
                    "_mm256_bsrli_epi128" | "_mm256_srli_si256" => {
                        imm8_const().map(kfrc_body::Simd128Op::Psrldq)
                    }
                    "_mm256_extracti128_si256" | "_mm256_extractf128_si256" => {
                        imm8_const().map(|imm| kfrc_body::Simd128Op::Extract128(imm & 1))
                    }
                    "_mm256_castsi128_si256" | "_mm256_zextsi128_si256" => {
                        Some(kfrc_body::Simd128Op::ZeroExt128To256)
                    }
                    _ => None,
                };
                op.map(|op| Rvalue::SimdWide {
                    bits: 256,
                    op,
                    args: vec![arg0],
                })
                .or_else(|| {
                    if !converter.cfg_supports_simd_wide(512)
                        || kfrc_cfg::PassEnv::get().is_disabled("x64_avx512_lane_ops")
                    {
                        return None;
                    }
                    let op_512 = match item_name.as_str() {
                        "_mm512_extracti32x4_epi32"
                        | "_mm512_extractf32x4_ps"
                        | "_mm512_extracti64x2_epi64"
                        | "_mm512_extractf64x2_pd" => {
                            imm8_const().map(|imm| kfrc_body::Simd128Op::Extract128(imm & 3))
                        }
                        "_mm512_castsi128_si512" | "_mm512_zextsi128_si512" => {
                            Some(kfrc_body::Simd128Op::ZeroExt128To256)
                        }
                        "_mm512_broadcast_i32x4" | "_mm512_broadcast_i64x2" => {
                            Some(kfrc_body::Simd128Op::Broadcast128)
                        }
                        _ => None,
                    };
                    op_512.map(|op| Rvalue::SimdWide {
                        bits: 512,
                        op,
                        args: vec![arg0],
                    })
                })
            } else {
                None
            }
        } else {
            let arg1 = Operand::Copy(Place::local(LocalId(2)));
            let op_128 = match item_name.as_str() {
                "_mm_unpacklo_epi64" => Some(kfrc_body::Simd128Op::PunpcklQdq),
                "_mm_unpackhi_epi64" => Some(kfrc_body::Simd128Op::PunpckhQdq),
                _ => None,
            };
            if let Some(op) = op_128 {
                Some(Rvalue::Simd128(op, vec![arg0, arg1]))
            } else if converter.cfg_supports_simd_wide(256) {
                let op = match item_name.as_str() {
                    "_mm256_max_epu8" => Some(kfrc_body::Simd128Op::MaxU8),
                    "_mm256_min_epu8" => Some(kfrc_body::Simd128Op::MinU8),
                    "_mm256_max_epi8" => Some(kfrc_body::Simd128Op::MaxS8),
                    "_mm256_min_epi8" => Some(kfrc_body::Simd128Op::MinS8),
                    "_mm256_unpacklo_epi64" => Some(kfrc_body::Simd128Op::PunpcklQdq),
                    "_mm256_unpackhi_epi64" => Some(kfrc_body::Simd128Op::PunpckhQdq),
                    "_mm256_inserti128_si256" | "_mm256_insertf128_si256" => {
                        imm8_const().map(|imm| kfrc_body::Simd128Op::Insert128(imm & 1))
                    }
                    "_mm256_permute2x128_si256" | "_mm256_permute2f128_si256" => {
                        imm8_const().map(kfrc_body::Simd128Op::Perm2x128)
                    }
                    "_mm256_alignr_epi8" => imm8_const()
                        .filter(|&imm| imm < 16)
                        .map(kfrc_body::Simd128Op::Palignr),
                    _ => None,
                };
                op.map(|op| Rvalue::SimdWide {
                    bits: 256,
                    op,
                    args: vec![arg0, arg1],
                })
            } else {
                None
            }
        };
        if let Some(rval) = rval_opt {
            converter
                .builder
                .push_statement(StatementKind::Assign(Place::local(ret), rval));
            converter.builder.finish_block(Terminator::Return, false);
            let mut body = converter.builder.finish();
            if use_shared_types {
                let mut c = cache.borrow_mut();
                c.shared_types = std::mem::take(&mut body.types);
                c.shared_ty_ids = converter.types;
            }
            return Ok(body);
        }
    }
    let need_names = crate::config::get().dump_body;
    for (local, declaration) in mir.local_decls.iter_enumerated() {
        if converter.local_map.contains_key(&local) {
            continue;
        }
        let ty = converter.ty(converter.monomorphize(declaration.ty));
        let mutability = convert_mutability(declaration.mutability);
        let name = if need_names {
            mir.var_debug_info.iter()
                .find(|info| matches!(info.value, mir::VarDebugInfoContents::Place(place) if place.local == local && place.projection.is_empty()))
                .map(|info| info.name.to_string())
        } else {
            None
        };
        let new_local = converter.builder.add_local(LocalDecl {
            ty,
            mutability,
            name,
        });
        converter.local_map.insert(local, new_local);
    }
    if let Some(local) = definition.spread_local {
        spread_parts.sort_by_key(|(field, _)| *field);
        let operands = spread_parts
            .into_iter()
            .map(|(_, part)| Operand::Copy(Place::local(part)))
            .collect();
        converter.builder.push_statement(StatementKind::Assign(
            Place::local(converter.local_id(local)),
            Rvalue::Aggregate(AggregateKind::Tuple, operands),
        ));
    }
    // Lazy instance-aware reachability: skip expensive `mono_reachable_as_bitset` on
    // single-block functions or CFGs with no `SwitchInt` (where simple DFS is 100% identical).
    let n_blocks = mir.basic_blocks.len();
    let has_switch_int = n_blocks > 1
        && mir
            .basic_blocks
            .iter()
            .any(|b| matches!(b.terminator().kind, mir::TerminatorKind::SwitchInt { .. }));
    let mono_reach = if has_switch_int {
        Some(mir::traversal::mono_reachable_as_bitset(mir, tcx, instance))
    } else {
        None
    };
    let simple_reach = if !has_switch_int && n_blocks > 1 {
        let mut vis = vec![false; n_blocks];
        let mut stack = vec![mir::START_BLOCK];
        vis[mir::START_BLOCK.as_usize()] = true;
        while let Some(bb) = stack.pop() {
            for succ in mir.basic_blocks[bb].terminator().successors() {
                if !vis[succ.as_usize()] {
                    vis[succ.as_usize()] = true;
                    stack.push(succ);
                }
            }
        }
        Some(vis)
    } else {
        None
    };
    let res: Result<(), String> = (|| {
        for (index, block) in mir.basic_blocks.iter_enumerated() {
            converter.current_block = kfrc_body::BlockId(index.as_u32());
            let is_reachable = if let Some(ref mr) = mono_reach {
                mr.contains(index)
            } else if let Some(ref sr) = simple_reach {
                sr[index.as_usize()]
            } else {
                true
            };
            if !is_reachable {
                converter
                    .builder
                    .finish_block(Terminator::Unreachable, block.is_cleanup);
                continue;
            }
            for statement in &block.statements {
                if let Some(statement) = converter.statement(statement)? {
                    converter.builder.push_statement(statement);
                }
            }
            let terminator = if matches!(
                block.terminator().kind,
                mir::TerminatorKind::SwitchInt { .. }
            ) {
                let mut successors = block.mono_successors(tcx, instance);
                match (successors.next(), successors.next()) {
                    (Some(target), None) => Terminator::Goto(kfrc_body::BlockId(target.as_u32())),
                    _ => converter.terminator(block.terminator())?,
                }
            } else {
                converter.terminator(block.terminator())?
            };
            converter.builder.finish_block(terminator, block.is_cleanup);
        }
        for (statements, terminator) in std::mem::take(&mut converter.pending_blocks) {
            for statement in statements {
                converter.builder.push_statement(statement);
            }
            converter.builder.finish_block(terminator, false);
        }
        Ok(())
    })();
    let mut body = converter.builder.finish();
    if use_shared_types {
        let mut c = cache.borrow_mut();
        c.shared_types = std::mem::take(&mut body.types);
        c.shared_ty_ids = converter.types;
    }
    res?;
    Ok(body)
}

struct Converter<'tcx> {
    tcx: TyCtxt<'tcx>,
    cache: std::rc::Rc<std::cell::RefCell<ExtractCache<'tcx>>>,
    instance: Instance<'tcx>,
    types: HashMap<Ty<'tcx>, TyId>,
    constants: ConstantCx<'tcx>,
    caller_location: Option<LocalId>,
    pending_blocks: Vec<(Vec<StatementKind>, Terminator)>,
    original_blocks: usize,
    current_block: kfrc_body::BlockId,
    local_map: HashMap<mir::Local, LocalId>,
    builder: BodyBuilder,
}

impl<'tcx> Converter<'tcx> {
    fn local_id(&self, local: mir::Local) -> LocalId {
        self.local_map[&local]
    }

    fn monomorphize<T>(&self, value: T) -> T
    where
        T: ty::TypeFoldable<TyCtxt<'tcx>>,
    {
        if self.instance.args.is_empty() && !value.has_aliases() {
            return self.tcx.erase_and_anonymize_regions(value);
        }
        self.instance.instantiate_mir_and_normalize_erasing_regions(
            self.tcx,
            TypingEnv::fully_monomorphized(),
            ty::EarlyBinder::bind(value),
        )
    }
}

fn convert_mutability(mutability: mir::Mutability) -> Mutability {
    match mutability {
        mir::Mutability::Mut => Mutability::Mut,
        mir::Mutability::Not => Mutability::Not,
    }
}
