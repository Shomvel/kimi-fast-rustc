//! Custom internal ABI selection (Issue #24 P1.1) and tracked layout lowering (F14).
//!
//! - Public / `extern` / address-taken functions use standard x86-64 System V ABI (`SysV`).
//! - Crate-internal non-address-taken functions returning multi-word aggregates opt into
//!   `InternalFast` (up to 4 return GPRs: `rax, rdx, rcx, r8`), avoiding forced SysV
//!   16-byte indirect stack spills.
//! - Crate-internal functions returning 2-variant `Result<T, E>` / `Option<T>` enums opt
//!   into `DualChannelResult`: hot `Ok` payload in `rax`, discriminant in `rdx`, cold `Err`
//!   only materialized on the error path.
//! - All layout/offset queries during lowering go through `TrackedQueryOracle` so every
//!   dependency is automatically registered in `QueryDeps` (F14 closure).

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{PassMode, TagEncoding, TyId, TypeShape};

use crate::alias::AliasDomain;
use crate::ir::{
    CallingConv, ConstData, Function, InstRec, IrStage, Opcode, ValueFact, ValueId, encode_binop,
};
use crate::summary::{FunctionSummary, TrackedQueryOracle};

/// Physical x86-64 GPR ABI register sequences.
pub const SYSV_ARG_REGS: [u8; 6] = [7, 6, 2, 1, 8, 9]; // rdi, rsi, rdx, rcx, r8, r9
pub const SYSV_RET_REGS: [u8; 2] = [0, 2]; // rax, rdx
pub const INTERNAL_FAST_RET_REGS: [u8; 4] = [0, 2, 1, 8]; // rax, rdx, rcx, r8

/// Select the optimal calling convention for `func` based on linkage/address-taken visibility.
pub fn select_calling_conv(
    func: &Function,
    is_internal: bool,
    is_address_taken: bool,
    oracle: &TrackedQueryOracle<'_>,
) -> CallingConv {
    if !is_internal || is_address_taken || func.abi.c_variadic {
        return CallingConv::SysV;
    }

    let ret_ty = func.return_ty;
    let sem = func.types.semantic();

    // Check for 2-variant Result/Option-shaped enum -> DualChannelResult!
    if sem.is_enum(ret_ty)
        && sem.variant_count(ret_ty) == Some(2)
        && let Some(sa) = oracle.size_align(ret_ty)
        && sa.size <= 32
    {
        return CallingConv::DualChannelResult {
            ok_variant: 0,
            err_variant: 1,
        };
    }

    // Check for medium internal aggregate (>16B, <=32B) that SysV would force onto the stack.
    if func.abi.ret == PassMode::Indirect
        && let Some(sa) = oracle.size_align(ret_ty)
        && sa.size > 16
        && sa.size <= 32
    {
        return CallingConv::InternalFast;
    }

    CallingConv::SysV
}

/// Lower semantic S-IR (aggregates, enums, slices, logical fields) into layout-explicit
/// L-IR while registering every queried layout fact in `oracle` (F14).
pub fn lower_layout(
    func: &mut Function,
    summaries: &HashMap<String, FunctionSummary>,
) -> crate::summary::QueryDeps {
    let types_clone = func.types.clone();
    let oracle = TrackedQueryOracle::new(&types_clone, summaries);

    // Record return and parameter layout queries so F14 cache keys always cover them.
    let _ = oracle.size_align(func.return_ty);
    for &pty in &func.param_tys {
        let _ = oracle.size_align(pty);
    }

    let u64_ty = func.types.table.intern(TypeShape::Int {
        width: kfrc_body::IntegerWidth::W64,
        signed: false,
    });

    // Walk every block and lower remaining un-folded semantic ops into scalar/word ops.
    for bi in 0..func.blocks.len() {
        let insts = std::mem::take(&mut func.blocks[bi].insts);
        let mut new_insts = Vec::with_capacity(insts.len());

        for v in insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::MakeVariant => {
                    let enum_ty = func.ty(v);
                    let _ = oracle.size_align(enum_ty);
                    let variant = rec.aux;
                    let fields: Vec<u32> = func.extra_slice(rec.a, rec.b).to_vec();
                    let tag_val = encode_variant_tag(&types_clone, enum_ty, variant);

                    // Lower to packed scalar (tag, payload0) when <= 2 words (fast register form!).
                    let tag_cid = func.add_const(ConstData::Scalar(u128::from(tag_val)));
                    let tag_v = func.alloc_inst(
                        InstRec::new(Opcode::Const, AliasDomain::NONE, tag_cid.0, 0, 0),
                        u64_ty,
                        ValueFact::Const(tag_val),
                    );
                    new_insts.push(tag_v);

                    if fields.is_empty() {
                        func.insts[v.index()] =
                            InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, tag_v.0, 0);
                        func.facts[v.index()] = ValueFact::Const(tag_val);
                    } else if fields.len() == 1 {
                        func.insts[v.index()] = InstRec::new(
                            Opcode::PackWords,
                            AliasDomain::NONE,
                            0,
                            tag_v.0,
                            fields[0],
                        );
                    } else {
                        // Keep multi-field packed aggregate after recording exact field offsets.
                        for f in 0..fields.len() as u32 {
                            let _ = oracle.field_offset(enum_ty, Some(variant), f);
                        }
                        let mut packed = Vec::with_capacity(fields.len() + 1);
                        packed.push(tag_v.0);
                        packed.extend_from_slice(&fields);
                        let (s, l) = func.push_extra(&packed);
                        func.insts[v.index()] =
                            InstRec::new(Opcode::MakeAggregate, AliasDomain::NONE, 0, s, l);
                    }
                    new_insts.push(v);
                }

                Opcode::Discriminant => {
                    let src = ValueId(rec.a);
                    let src_ty = func.ty(src);
                    let _ = oracle.size_align(src_ty);
                    // Extract tag word (word 0 of packed variant) and map niche if needed.
                    if let Some(el) = types_clone.enums.get(&src_ty) {
                        match &el.encoding {
                            TagEncoding::Single { discriminant, .. } => {
                                let cid = func.add_const(ConstData::Scalar(*discriminant));
                                func.insts[v.index()] =
                                    InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0);
                                func.facts[v.index()] = ValueFact::Const(*discriminant as u64);
                            }
                            TagEncoding::Niche {
                                untagged_variant,
                                niche_start,
                                ..
                            } => {
                                // Extract word 0 and compare against niche_start.
                                let w0 = func.alloc_inst(
                                    InstRec::new(
                                        Opcode::ExtractWord,
                                        AliasDomain::NONE,
                                        0,
                                        src.0,
                                        0,
                                    ),
                                    u64_ty,
                                    ValueFact::Unknown,
                                );
                                new_insts.push(w0);
                                let niche_c =
                                    func.add_const(ConstData::Scalar(*niche_start));
                                let niche_v = func.alloc_inst(
                                    InstRec::new(Opcode::Const, AliasDomain::NONE, niche_c.0, 0, 0),
                                    u64_ty,
                                    ValueFact::Const(*niche_start as u64),
                                );
                                new_insts.push(niche_v);
                                let _ = untagged_variant;
                                func.insts[v.index()] = InstRec::new(
                                    Opcode::BinOp,
                                    AliasDomain::NONE,
                                    encode_binop(kfrc_body::BinaryOp::Ne),
                                    w0.0,
                                    niche_v.0,
                                );
                            }
                            _ => {
                                func.insts[v.index()] = InstRec::new(
                                    Opcode::ExtractWord,
                                    AliasDomain::NONE,
                                    0,
                                    src.0,
                                    0,
                                );
                            }
                        }
                    } else {
                        func.insts[v.index()] =
                            InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 0, src.0, 0);
                    }
                    new_insts.push(v);
                }

                Opcode::VariantPayload => {
                    let src = ValueId(rec.a);
                    let src_ty = func.ty(src);
                    let _ = oracle.field_offset(src_ty, Some(rec.aux), rec.b);
                    // Word 0 holds tag, payload field `b` sits at word `b + 1`.
                    func.insts[v.index()] =
                        InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, rec.b + 1, src.0, 0);
                    new_insts.push(v);
                }

                Opcode::MakeSlice => {
                    func.insts[v.index()] =
                        InstRec::new(Opcode::PackWords, rec.alias, 0, rec.a, rec.b);
                    new_insts.push(v);
                }

                Opcode::SlicePtr => {
                    func.insts[v.index()] =
                        InstRec::new(Opcode::ExtractWord, rec.alias, 0, rec.a, 0);
                    new_insts.push(v);
                }

                Opcode::SliceLen => {
                    func.insts[v.index()] =
                        InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 1, rec.a, 0);
                    new_insts.push(v);
                }

                Opcode::Field => {
                    let src_ty = func.ty(ValueId(rec.a));
                    let _ = oracle.field_offset(src_ty, None, rec.aux);
                    func.insts[v.index()] =
                        InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, rec.aux, rec.a, 0);
                    new_insts.push(v);
                }

                Opcode::Call => {
                    let callee_sym = func.callees[rec.aux as usize].symbol.clone();
                    let _ = oracle.callee_summary(&callee_sym);
                    new_insts.push(v);
                }

                _ => new_insts.push(v),
            }
        }
        func.blocks[bi].insts = new_insts;
    }

    func.stage = IrStage::Layout;
    func.recompute_uses();
    oracle.finish_deps()
}

fn encode_variant_tag(types: &kfrc_body::RecordedTypes, enum_ty: TyId, variant: u32) -> u64 {
    if let Some(el) = types.enums.get(&enum_ty) {
        match &el.encoding {
            TagEncoding::Direct { discriminants } => {
                if let Some(&d) = discriminants.get(variant as usize) {
                    return d as u64;
                }
            }
            TagEncoding::Single { discriminant, .. } => return *discriminant as u64,
            TagEncoding::Niche {
                untagged_variant,
                niche_start,
                ..
            } => {
                return if variant == *untagged_variant {
                    niche_start.wrapping_add(1) as u64
                } else {
                    *niche_start as u64
                };
            }
            TagEncoding::Empty => return 0,
        }
    }
    types
        .semantic()
        .discriminant(enum_ty, variant)
        .unwrap_or(u128::from(variant)) as u64
}
