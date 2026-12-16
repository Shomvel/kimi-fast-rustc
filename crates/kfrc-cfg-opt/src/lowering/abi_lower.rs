//! L1 Semantic IR → L2 Layout-Explicit Machine-SSA lowering (`abi_lower`).
//!
//! Lowers all S-IR-only opcodes directly against `&RecordedTypes` with zero
//! `TrackedQueryOracle` / `RefCell<QueryDeps>` overhead:
//! - `MakeVariant`, `Discriminant`, `VariantPayload` (L15 16B Niche & real field offsets)
//! - `Field`, `UpdateField`, `MakeAggregate` (layout-exact; handles compact `{ u32, u32 }`,
//!   reordered structs, leading ZSTs, `>= 3` fields, and `TypeShape::Simd` subfields)
//! - `MakeSlice`, `SlicePtr`, `SliceLen`
//! - `BoundsCheck` (mid-block unsigned `BinOp(Lt)` + `Branch` to shared cold `Trap`)
//! - `HeapAlloc` / 3-arg `HeapFree` (L46 nullable `__rust_alloc` / `__rust_alloc_zeroed` /
//!   `__rust_dealloc(ptr, size, align)`)
//! - `Assume` / `Escape` (erased)

use kfrc_body::{
    BinaryOp, CastKind, FunctionAbi, IntegerWidth, Mutability, PassMode, RecordedTypes, TagEncoding,
    TyId, TypeOracle, TypeShape,
};
use kfrc_cfg_ir::abi::{
    emit_niche_discriminant, encode_niche_tag, encode_variant_tag, field_byte_offset_in,
    niche_tag_mask, normalize_disc_for_ty_in,
};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, CalleeDecl, ConstData, Function, InstRec, JumpTarget, Opcode,
    StackSlotDecl, Terminator, TrapKind, ValueFact, ValueId, encode_cast,
};

/// True if `ty` is a scalar integer, bool, char, pointer, or reference (Bank-0 GPR value).
fn is_gpr_scalar_or_ptr(types: &RecordedTypes, ty: TyId) -> bool {
    matches!(
        types.shape(ty),
        TypeShape::Int { .. }
            | TypeShape::Bool
            | TypeShape::Char
            | TypeShape::RawPointer { .. }
            | TypeShape::Reference { .. }
            | TypeShape::PlaceAddress { .. }
    )
}

/// Emit a value-copy or explicit bitcast (`Cast(Transmute)`) if `src` and `dst_ty` cross
/// register banks (`Int <-> Float` or `ScalarPair <-> Vec`) or differ in scalar integer width (L41).
fn copy_or_bitcast_rec(
    func: &Function,
    types: &RecordedTypes,
    src: ValueId,
    dst_ty: TyId,
) -> InstRec {
    let src_ty = func.ty(src);
    let alias = func.value_ptr_alias(src);
    if src_ty == dst_ty {
        return InstRec::new(Opcode::Copy, alias, 0, src.0, 0);
    }
    let d_vec = Function::vec_width_bits_in(types, dst_ty);
    let s_vec = Function::vec_width_bits_in(types, src_ty);
    if d_vec.is_some() || s_vec.is_some() {
        if d_vec == s_vec {
            return InstRec::new(Opcode::Copy, alias, 0, src.0, 0);
        }
        return InstRec::new(
            Opcode::Cast,
            alias,
            encode_cast(CastKind::Transmute),
            src.0,
            0,
        );
    }
    let d = types.shape(dst_ty);
    let s = types.shape(src_ty);
    let needs_cast = match (d, s) {
        (TypeShape::Float { bits: db }, TypeShape::Float { bits: sb }) => db != sb,
        (TypeShape::Float { .. }, _) | (_, TypeShape::Float { .. }) => true,
        (TypeShape::Int { width: dw, .. }, TypeShape::Int { width: sw, .. }) => {
            dw.bits(64) != sw.bits(64)
        }
        (TypeShape::Bool, TypeShape::Int { width, .. })
        | (TypeShape::Int { width, .. }, TypeShape::Bool) => width.bits(64) != 8,
        (TypeShape::Char, TypeShape::Int { width, .. })
        | (TypeShape::Int { width, .. }, TypeShape::Char) => width.bits(64) != 32,
        (TypeShape::Bool, TypeShape::Char) | (TypeShape::Char, TypeShape::Bool) => true,
        _ => false,
    };
    if needs_cast {
        InstRec::new(
            Opcode::Cast,
            alias,
            encode_cast(CastKind::Transmute),
            src.0,
            0,
        )
    } else {
        InstRec::new(Opcode::Copy, alias, 0, src.0, 0)
    }
}

mod layout;

pub fn lower_abi_and_semantics(func: &mut Function) {
    super::checked_tuple::materialize_compact_results(func);
    // Clear any stale lifetime snapshot; exact post-lowering/post-fsched coordinates are
    // extracted at the end of `post_lir::run_post_lir` right before `LirFunction::try_seal`.
    func.clear_slot_lifetimes();
    let u64_ty = func.types.intern_shape(TypeShape::Int {
        width: IntegerWidth::W64,
        signed: false,
    });
    let usize_ty = func.types.intern_shape(TypeShape::Int {
        width: IntegerWidth::Pointer,
        signed: false,
    });
    let bool_ty = func.types.intern_shape(TypeShape::Bool);
    let unit_ty = func.types.intern_shape(TypeShape::Unit);
    let u8_ty = func.types.intern_shape(TypeShape::Int {
        width: IntegerWidth::W8,
        signed: false,
    });
    let raw_ptr_u8_ty = func.types.intern_shape(TypeShape::RawPointer {
        pointee: u8_ty,
        mutability: Mutability::Mut,
    });

    // Move `func.types` out (O(1), zero clone) so we can read layouts while mutating `func`.
    let types = std::mem::take(&mut func.types);
    let layout = layout::Layout { types: &types, word: u64_ty, unit: unit_ty, ptr: raw_ptr_u8_ty };

    // Lazily created shared cold Trap block for `BoundsCheck` mid-block splits (ir-and-simd.md §2.3).
    let mut shared_bounds_trap_bb: Option<BlockId> = None;
    let mut did_split_block = false;

    // Worklist-style index loop: `BoundsCheck` mid-block splits append `cont_bb` to `func.blocks`,
    // so `while bi < func.blocks.len()` guarantees every newly created continuation block is lowered!
    let mut bi = 0usize;
    while bi < func.blocks.len() {
        let insts = std::mem::take(&mut func.blocks[bi].insts);
        let mut new_insts = Vec::with_capacity(insts.len());
        let mut iter = insts.into_iter();

        while let Some(v) = iter.next() {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::MakeVariant
                | Opcode::Discriminant
                | Opcode::VariantPayload
                | Opcode::Field
                | Opcode::MakeAggregate
                | Opcode::UpdateField => layout.lower(func, v, rec, &mut new_insts),

                Opcode::MakeSlice => {
                    *func.inst_mut(v) =
                        InstRec::new(Opcode::PackWords, rec.alias, 0, rec.a, rec.b);
                    new_insts.push(v);
                }

                Opcode::SlicePtr => {
                    *func.inst_mut(v) =
                        InstRec::new(Opcode::ExtractWord, rec.alias, 0, rec.a, 0);
                    new_insts.push(v);
                }

                Opcode::SliceLen => {
                    *func.inst_mut(v) =
                        InstRec::extract_word(ValueId(rec.a), 1);
                    new_insts.push(v);
                }

                Opcode::BoundsCheck => {
                    // Stage 3 §2.3: Mid-block CFG split into unsigned `BinOp(Lt, idx, len)`
                    // (`flags = NONE`, strictly unsigned!) + `Branch(cont_bb, shared_trap_bb)`.
                    let idx = ValueId(rec.a);
                    let len = ValueId(rec.b);
                    let trap_bb = match shared_bounds_trap_bb {
                        Some(tb) => tb,
                        None => {
                            let tb = func.new_block();
                            func.blocks[tb.index()].is_cold = true;
                            func.blocks[tb.index()].loop_depth = 0;
                            func.blocks[tb.index()].term = Terminator::Trap {
                                reason: TrapKind::BoundsCheck,
                            };
                            shared_bounds_trap_bb = Some(tb);
                            tb
                        }
                    };
                    let cont_bb = func.new_block();
                    let cur_depth = func.blocks[bi].loop_depth;
                    let cur_cold = func.blocks[bi].is_cold;
                    let orig_term = std::mem::replace(
                        &mut func.blocks[bi].term,
                        Terminator::Unreachable,
                    );
                    let remaining: Vec<ValueId> = iter.collect();
                    func.blocks[cont_bb.index()].insts = remaining;
                    func.blocks[cont_bb.index()].term = orig_term;
                    func.blocks[cont_bb.index()].loop_depth = cur_depth;
                    func.blocks[cont_bb.index()].is_cold = cur_cold;
                    func.blocks[cont_bb.index()].returns_err = func.blocks[bi].returns_err;

                    // Rewrite `v` dead and emit unsigned `cond = Lt(idx, len)` in `bi`.
                    func.inst_mut(v).mark_dead();
                    let cond = func.alloc_inst(
                        InstRec::binop(BinaryOp::Lt, false, idx.0, len.0),
                        bool_ty,
                        ValueFact::UnsignedRange { min: 0, max: 1 },
                    );
                    new_insts.push(cond);
                    func.blocks[bi].term = Terminator::branch(
                        cond,
                        JumpTarget::empty(cont_bb),
                        JumpTarget::empty(trap_bb),
                    );
                    did_split_block = true;
                    break;
                }

                Opcode::HeapAlloc => {
                    // L46 + Backend v3 M4: Read `HeapAllocDecl` from `Function::heap_allocs`
                    // (preserving exact v0-mangled Rust 1.94+ allocator shim symbols when present)
                    // and fallible nullable contract (`ValueFact::Unknown`).
                    let decl = func.heap_alloc_decl(rec.aux);
                    let symbol = if let Some(sid) = decl.alloc_sym {
                        func.symbols
                            .get(sid as usize)
                            .cloned()
                            .unwrap_or_else(|| {
                                if decl.zeroed {
                                    "__rust_alloc_zeroed".to_owned()
                                } else {
                                    "__rust_alloc".to_owned()
                                }
                            })
                    } else if decl.zeroed {
                        "__rust_alloc_zeroed".to_owned()
                    } else {
                        "__rust_alloc".to_owned()
                    };
                    let callee_id = func.add_callee(CalleeDecl::sysv(symbol, FunctionAbi::direct(2)));
                    let (start, len) = func.push_extra(&[rec.a, rec.b]);
                    *func.inst_mut(v) = InstRec::new(
                        Opcode::Call,
                        AliasDomain::SHARED_UNKNOWN,
                        callee_id.0,
                        start,
                        len,
                    );
                    func.set_fact(v, ValueFact::Unknown);
                    new_insts.push(v);
                }

                Opcode::HeapFree => {
                    // L46: Losslessly lower 3-arg `HeapFree([ptr, size, align])` to
                    // `Call(__rust_dealloc(ptr, size, align))`.
                    let ops: Vec<u32> = func.extra_slice(rec.a, rec.b).to_vec();
                    let (ptr_raw, size_raw, align_raw) = if ops.len() >= 3 {
                        (ops[0], ops[1], ops[2])
                    } else {
                        let align_v = func.alloc_scalar(1, usize_ty);
                        new_insts.push(align_v);
                        (
                            ops.first().copied().unwrap_or(0),
                            ops.get(1).copied().unwrap_or(0),
                            align_v.0,
                        )
                    };
                    let dealloc_symbol = if rec.aux >= 1 {
                        func.symbols
                            .get((rec.aux - 1) as usize)
                            .cloned()
                            .unwrap_or_else(|| "__rust_dealloc".to_owned())
                    } else {
                        "__rust_dealloc".to_owned()
                    };
                    let callee_id = func.add_callee(
                        CalleeDecl::sysv(dealloc_symbol, FunctionAbi::fixed(vec![PassMode::Direct; 3], PassMode::Ignore)),
                    );
                    let (start, len) = func.push_extra(&[ptr_raw, size_raw, align_raw]);
                    *func.inst_mut(v) = InstRec::new(
                        Opcode::Call,
                        AliasDomain::SHARED_UNKNOWN,
                        callee_id.0,
                        start,
                        len,
                    );
                    new_insts.push(v);
                }

                Opcode::Assume | Opcode::Escape => {
                    // Semantic proof / escape markers already consumed by S-IR passes; erase.
                    func.inst_mut(v).mark_dead();
                }

                Opcode::StorageLive | Opcode::StorageDead => {
                    // C3: Keep `StorageLive`/`StorageDead` markers alive through `legalize_i128`,
                    // `cleanup_layout_cfg`, and `fsched` so exact final L-IR single-block slot
                    // lifetimes are extracted and erased right before `LirFunction::try_seal`.
                    new_insts.push(v);
                }

                _ => new_insts.push(v),
            }
        }
        func.blocks[bi].insts = new_insts;
        bi += 1;
    }

    func.types = types;
    if did_split_block {
        func.analyze_cfg_and_escapes();
    }
}
