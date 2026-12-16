// Optimization algorithms adapted from 0xtlt/forge (https://github.com/0xtlt/forge),
// crates/forge-opt/src/{smallcopy,slicecmp,switch_lut,heapfwd,tagsplit}.rs.
// Licensed under MIT OR Apache-2.0.

//! Forge-inspired scalar, memory, and enum micro-passes for `kfrc-cfg-opt` (Issue #29 Part 2):
//! - [`run_smallcopy`]: inline short unknown-length byte copies (`n <= 16`) via load-before-store
//!   overlapping 1/4/8B ops (memmove-safe).
//! - [`run_slice_cmp`]: inline first-byte fast path before `memcmp`/`bcmp`.
//! - [`run_switch_lut`]: lower dense constant-producing `Switch` terminators to `.rodata` LUTs.
//! - [`run_heapfwd`]: eliminate read-only heap clones (`HeapAlloc` + `CopyBytes` + read-only uses + `HeapFree`).
//! - [`run_tagsplit`]: specialize merge blocks on constant incoming tag/discriminant block params.

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{
    BinaryOp, CastKind, DataBinding, DataObject, IntegerWidth, Mutability, TypeShape,
};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, ConstData, Function, InstRec, JumpTarget, Opcode, RangeU32, Terminator,
    ValueFact, ValueId, decode_binop, decode_cast,
};


#[cfg(test)]
use kfrc_body::SizeAlign;

pub mod pea;
pub(crate) mod prefix_lut;
pub mod slice_cmp;
pub mod smallcopy;
pub mod switch_lut;
pub mod tagsplit;

pub use pea::{PeaStats, run_partial_escape_analysis};
pub use slice_cmp::run_slice_cmp;
pub use smallcopy::run_smallcopy;
pub use switch_lut::run_switch_lut;
pub use tagsplit::run_tagsplit;
pub use crate::loops::heap_opt::run_heapfwd;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScalarExtStats {
    pub smallcopies_inlined: u32,
    pub slice_cmps_inlined: u32,
    pub switches_lut_lowered: u32,
    pub prefix_tables: u32,
    pub heap_copies_forwarded: u32,
    pub tag_regions_split: u32,
}

pub(crate) use crate::util::const_scalar_of as scalar_const_u64;

pub(crate) fn plain_target(block: BlockId) -> JumpTarget {
    JumpTarget::empty(block)
}

pub(crate) fn emit_scalar_const(func: &mut Function, bb: BlockId, val: u64, ty: kfrc_body::TyId) -> ValueId {
    func.emit_scalar(bb, val as u128, ty)
}

pub(crate) fn intern_u8(func: &mut Function) -> kfrc_body::TyId {
    func.types.intern_int(IntegerWidth::W8, false)
}

pub(crate) fn intern_u32(func: &mut Function) -> kfrc_body::TyId {
    func.types.intern_int(IntegerWidth::W32, false)
}

pub(crate) fn intern_u64(func: &mut Function) -> kfrc_body::TyId {
    func.types.intern_int(IntegerWidth::W64, false)
}

pub(crate) fn intern_bool(func: &mut Function) -> kfrc_body::TyId {
    func.types.intern_bool()
}

pub(crate) fn intern_ptr_u8(func: &mut Function) -> kfrc_body::TyId {
    let u8_ty = intern_u8(func);
    func.types.intern_thin_ptr(u8_ty, Mutability::Not)
}


#[cfg(test)]
mod tests {
    use super::*;
    use kfrc_body::{FunctionAbi, PassMode, RecordedTypes};
    use kfrc_cfg_ir::eval::{EvalValue, eval_function};
    use kfrc_cfg_ir::ir::{CalleeDecl, CallingConv, StackSlotDecl};
    use kfrc_cfg_ir::verify::verify_function;

    fn test_abi(n_args: usize, has_ret: bool) -> FunctionAbi {
        FunctionAbi::fixed(
            vec![PassMode::Direct; n_args],
            if has_ret { PassMode::Direct } else { PassMode::Ignore },
        )
    }

    fn add_fn_param(f: &mut Function, ty: kfrc_body::TyId) -> ValueId {
        let idx = f.param_values.len() as u32;
        let v = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, idx, 0, 0), ty);
        f.param_values.push(v);
        f.param_tys.push(ty);
        v
    }

    #[test]
    fn switch_lut_lowers_dense_switch_and_matches_eval() {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern_int(IntegerWidth::W64, false);
        let u8_ty = types.intern_int(IntegerWidth::W8, false);
        let mut f = Function::new("sw_lut", test_abi(1, true), u8_ty, types);
        let bb0 = f.new_block();
        let p = add_fn_param(&mut f, u64_ty);
        let mut cases = Vec::new();
        let vals = [10u64, 42, 7, 99, 13, 255];
        for (i, &val) in vals.iter().enumerate() {
            let b = f.new_block();
            let c = emit_scalar_const(&mut f, b, val, u8_ty);
            f.blocks[b.index()].term = Terminator::Return(Some(c));
            cases.push(((i as u64) + 100, plain_target(b)));
        }
        let b_def = f.new_block();
        let c_def = emit_scalar_const(&mut f, b_def, 3, u8_ty);
        f.blocks[b_def.index()].term = Terminator::Return(Some(c_def));
        f.blocks[bb0.index()].term = Terminator::Switch {
            discriminant: p,
            cases,
            otherwise: plain_target(b_def),
        };
        f.recompute_uses();
        verify_function(&f).unwrap();

        let orig = f.clone();
        let n = run_switch_lut(&mut f);
        assert_eq!(n, 1);
        assert_eq!(f.data_objects.len(), 1);
        verify_function(&f).unwrap();

        let empty = HashMap::default();
        for x in [0u64, 99, 100, 101, 102, 103, 104, 105, 106, 500] {
            let r1 = eval_function(&orig, &[EvalValue::Scalar(x)], &empty).unwrap();
            let r2 = eval_function(&f, &[EvalValue::Scalar(x)], &empty).unwrap();
            assert_eq!(r1.value, r2.value, "mismatch for x={x}");
        }
    }

    #[test]
    fn smallcopy_inlines_short_copy_and_preserves_semantics() {
        let mut types = RecordedTypes::new();
        let u8_ty = types.intern_int(IntegerWidth::W8, false);
        let u64_ty = types.intern_int(IntegerWidth::W64, false);
        let ptr_ty = types.intern_thin_ptr(u8_ty, Mutability::Mut);
        let mut f = Function::new("sc", test_abi(1, true), u64_ty, types);
        let bb0 = f.new_block();
        let p_len = add_fn_param(&mut f, u64_ty);
        let s_src = f.add_slot(StackSlotDecl {
            ty: u64_ty,
            size: 32,
            align: 8,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
        });
        let s_dst = f.add_slot(StackSlotDecl {
            ty: u64_ty,
            size: 32,
            align: 8,
            alias: AliasDomain::local(1),
            is_indirect_ret: false,
        });
        let p_src = f.emit_slot_addr(bb0, s_src, AliasDomain::local(0), ptr_ty);
        let p_dst = f.emit_slot_addr(bb0, s_dst, AliasDomain::local(1), ptr_ty);
        let magic = emit_scalar_const(&mut f, bb0, 0x0102_0304_0506_0708, u64_ty);
        f.emit_store(bb0, AliasDomain::local(0), p_src, 0, magic, u64_ty);
        let zero = emit_scalar_const(&mut f, bb0, 0, u64_ty);
        f.emit_store(bb0, AliasDomain::local(1), p_dst, 0, zero, u64_ty);
        let (es, el) = f.push_extra(&[p_dst.0, p_src.0, p_len.0]);
        f.emit(bb0, InstRec::new(Opcode::CopyBytes, AliasDomain::SHARED_UNKNOWN, 1, es, el), u64_ty);
        let out = f.emit_load(bb0, AliasDomain::local(1), p_dst, 0, u64_ty);
        f.blocks[bb0.index()].term = Terminator::Return(Some(out));
        f.recompute_uses();
        verify_function(&f).unwrap();

        let orig = f.clone();
        assert_eq!(run_smallcopy(&mut f), 1);
        verify_function(&f).unwrap();

        let empty = HashMap::default();
        for len in [0u64, 1, 2, 3, 4, 5, 7, 8, 12, 16, 20] {
            let r1 = eval_function(&orig, &[EvalValue::Scalar(len)], &empty).unwrap();
            let r2 = eval_function(&f, &[EvalValue::Scalar(len)], &empty).unwrap();
            assert_eq!(r1.value, r2.value, "smallcopy mismatch for len={len}");
        }
    }

    #[test]
    fn smallcopy_samples_before_any_overlapping_write() {
        use kfrc_cfg_ir::eval::{Memory, eval_function_with_memory};

        let mut types = RecordedTypes::new();
        let byte = types.intern_int(IntegerWidth::W8, false);
        let word = types.intern_int(IntegerWidth::W64, false);
        let ptr = types.intern_thin_ptr(byte, Mutability::Mut);
        let unit = types.intern_unit();
        let abi = FunctionAbi::fixed(vec![PassMode::Direct; 3], PassMode::Ignore);
        let mut f = Function::new("overlap", abi, unit, types);
        let entry = f.new_block();
        let args = [ptr, ptr, word].map(|ty| f.add_param(ty, ValueFact::Unknown, 0).0);
        let (start, count) = f.push_extra(&args);
        let rec = InstRec::new(Opcode::CopyBytes, AliasDomain::SHARED_UNKNOWN, 1, start, count);
        f.emit(entry, rec, unit);
        f.set_term(entry, Terminator::Return(None));
        f.analyze_cfg_and_uses();
        assert_eq!(run_smallcopy(&mut f), 1);
        verify_function(&f).unwrap();
        for n in 0..=17 {
            for dst in 0..=34 {
                let mut expected = std::array::from_fn::<_, 51, _>(|i| i as u8);
                let mut mem = Memory::new();
                let base = mem.alloc(expected.len(), 8);
                mem.write_bytes(base, &expected).unwrap();
                expected.copy_within(17..17 + n, dst);
                let args = [base + dst as u64, base + 17, n as u64].map(EvalValue::Scalar);
                eval_function_with_memory(&f, &args, &HashMap::default(), &mut mem).unwrap();
                assert_eq!(mem.read_bytes(base, 51).unwrap(), expected, "n={n} dst={dst}");
            }
        }
    }

    #[test]
    fn heapfwd_eliminates_readonly_heap_clone() {
        let mut types = RecordedTypes::new();
        let u8_ty = types.intern_int(IntegerWidth::W8, false);
        let u64_ty = types.intern_int(IntegerWidth::W64, false);
        let ptr_ty = types.intern_thin_ptr(u8_ty, Mutability::Mut);
        let mut f = Function::new("hf", test_abi(0, true), u64_ty, types);
        let bb0 = f.new_block();
        let s_src = f.add_slot(StackSlotDecl {
            ty: u64_ty,
            size: 8,
            align: 8,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
        });
        let p_src = f.emit_slot_addr(bb0, s_src, AliasDomain::local(0), ptr_ty);
        let val = emit_scalar_const(&mut f, bb0, 0xCAFE_BABE, u64_ty);
        f.emit_store(bb0, AliasDomain::local(0), p_src, 0, val, u64_ty);
        let c8 = emit_scalar_const(&mut f, bb0, 8, u64_ty);
        let p_heap = f.append_inst(bb0, InstRec::new(Opcode::HeapAlloc, AliasDomain::SHARED_UNKNOWN, 0, c8.0, c8.0), ptr_ty, ValueFact::NonNull);
        let (es, el) = f.push_extra(&[p_heap.0, p_src.0, c8.0]);
        f.emit(bb0, InstRec::new(Opcode::CopyBytes, AliasDomain::SHARED_UNKNOWN, 1, es, el), u64_ty);
        let loaded = f.emit_load(bb0, AliasDomain::SHARED_UNKNOWN, p_heap, 0, u64_ty);
        let (fs, fl) = f.push_extra(&[p_heap.0, c8.0, c8.0]);
        f.emit(bb0, InstRec::new(Opcode::HeapFree, AliasDomain::SHARED_UNKNOWN, 0, fs, fl), u64_ty);
        f.blocks[bb0.index()].term = Terminator::Return(Some(loaded));
        f.recompute_uses();
        verify_function(&f).unwrap();

        assert_eq!(run_heapfwd(&mut f), 1);
        verify_function(&f).unwrap();
        let empty = HashMap::default();
        let r = eval_function(&f, &[], &empty).unwrap();
        assert_eq!(r.value, EvalValue::Scalar(0xCAFE_BABE));
        assert!(f.insts().iter().all(|r| r.is_dead() || r.op != Opcode::HeapAlloc));
    }

    #[test]
    fn tagsplit_clones_const_tag_merge() {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern_int(IntegerWidth::W64, false);
        let bool_ty = types.intern_bool();
        let mut f = Function::new("ts", test_abi(1, true), u64_ty, types);
        let bb0 = f.new_block();
        let bb_a = f.new_block();
        let bb_b = f.new_block();
        let bb_m = f.new_block();
        let bb_yes = f.new_block();
        let bb_no = f.new_block();
        let cond_p = add_fn_param(&mut f, bool_ty);
        f.blocks[bb0.index()].term =
            Terminator::branch(cond_p, plain_target(bb_a), plain_target(bb_b));
        let c1 = emit_scalar_const(&mut f, bb_a, 1, u64_ty);
        let ea = f.push_edge_args(&[c1]);
        f.blocks[bb_a.index()].term = Terminator::Goto(JumpTarget::new(bb_m, ea));
        let c0 = emit_scalar_const(&mut f, bb_b, 0, u64_ty);
        let eb = f.push_edge_args(&[c0]);
        f.blocks[bb_b.index()].term = Terminator::Goto(JumpTarget::new(bb_m, eb));

        let tag_p = f.add_block_param(bb_m, u64_ty);
        let k1 = emit_scalar_const(&mut f, bb_m, 1, u64_ty);
        let eq = f.emit_binop(bb_m, BinaryOp::Eq, tag_p, k1, bool_ty);
        f.blocks[bb_m.index()].term =
            Terminator::branch(eq, plain_target(bb_yes), plain_target(bb_no));
        let r1 = emit_scalar_const(&mut f, bb_yes, 111, u64_ty);
        f.blocks[bb_yes.index()].term = Terminator::Return(Some(r1));
        let r0 = emit_scalar_const(&mut f, bb_no, 222, u64_ty);
        f.blocks[bb_no.index()].term = Terminator::Return(Some(r0));
        f.recompute_uses();
        verify_function(&f).unwrap();

        let orig = f.clone();
        assert_eq!(run_tagsplit(&mut f), 2);
        verify_function(&f).unwrap();
        let empty = HashMap::default();
        for c in [0u64, 1] {
            let a = eval_function(&orig, &[EvalValue::Scalar(c)], &empty).unwrap();
            let b = eval_function(&f, &[EvalValue::Scalar(c)], &empty).unwrap();
            assert_eq!(a.value, b.value);
        }
    }

    #[test]
    fn slice_cmp_inlines_first_byte_check() {
        let mut types = RecordedTypes::new();
        let u8_ty = types.intern_int(IntegerWidth::W8, false);
        let u64_ty = types.intern_int(IntegerWidth::W64, false);
        let i32_ty = types.intern_int(IntegerWidth::W32, true);
        let ptr_ty = types.intern_thin_ptr(u8_ty, Mutability::Not);
        let mut f = Function::new("scmp", test_abi(3, true), i32_ty, types);
        let bb0 = f.new_block();
        let pa = add_fn_param(&mut f, ptr_ty);
        let pb = add_fn_param(&mut f, ptr_ty);
        let plen = add_fn_param(&mut f, u64_ty);
        let cid = f.add_callee(CalleeDecl {
            symbol: "memcmp".into(),
            calling_conv: CallingConv::SysV,
            abi: test_abi(3, true),
            atomic_kind: None,
        });
        let (es, el) = f.push_extra(&[pa.0, pb.0, plen.0]);
        let res = f.emit(bb0, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, es, el), i32_ty);
        f.blocks[bb0.index()].term = Terminator::Return(Some(res));
        f.recompute_uses();
        verify_function(&f).unwrap();

        assert_eq!(run_slice_cmp(&mut f), 1);
        verify_function(&f).unwrap();
        assert_eq!(f.blocks.len(), 4);
    }

    #[test]
    fn switch_lut_bitmask_membership_matches_eval() {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern_int(IntegerWidth::W64, false);
        let mut f = Function::new("shlex_sw", test_abi(1, true), u64_ty, types);
        let p = add_fn_param(&mut f, u64_ty);
        let bb0 = f.new_block();
        let bb_hit = f.new_block();
        let bb_nl = f.new_block();
        let bb_other = f.new_block();

        // Non-constant arms (using `p + k`) so Stage A doesn't fire and Stage B bitmask membership fires!
        let c1 = emit_scalar_const(&mut f, bb_hit, 1, u64_ty);
        let r_hit = f.emit_binop(bb_hit, BinaryOp::Add, p, c1, u64_ty);
        f.blocks[bb_hit.index()].term = Terminator::Return(Some(r_hit));

        let c2 = emit_scalar_const(&mut f, bb_nl, 2, u64_ty);
        let r_nl = f.emit_binop(bb_nl, BinaryOp::Add, p, c2, u64_ty);
        f.blocks[bb_nl.index()].term = Terminator::Return(Some(r_nl));

        let c3 = emit_scalar_const(&mut f, bb_other, 3, u64_ty);
        let r_other = f.emit_binop(bb_other, BinaryOp::Add, p, c3, u64_ty);
        f.blocks[bb_other.index()].term = Terminator::Return(Some(r_other));

        // Exact `shlex` pattern: `[34, 36, 92, 96 => bb_hit, 10 => bb_nl, _ => bb_other]`!
        f.blocks[bb0.index()].term = Terminator::Switch {
            discriminant: p,
            cases: vec![
                (36, plain_target(bb_hit)),
                (96, plain_target(bb_hit)),
                (34, plain_target(bb_hit)),
                (92, plain_target(bb_hit)),
                (10, plain_target(bb_nl)),
            ],
            otherwise: plain_target(bb_other),
        };
        f.recompute_uses();
        verify_function(&f).unwrap();

        let orig = f.clone();
        assert_eq!(run_switch_lut(&mut f), 1);
        verify_function(&f).unwrap();
        assert!(f.blocks.iter().all(|b| !matches!(b.term, Terminator::Switch { .. })));

        let empty = HashMap::default();
        for x in [0u64, 9, 10, 11, 33, 34, 35, 36, 37, 91, 92, 93, 95, 96, 97, 255] {
            let e1 = eval_function(&orig, &[EvalValue::Scalar(x)], &empty).unwrap();
            let e2 = eval_function(&f, &[EvalValue::Scalar(x)], &empty).unwrap();
            assert_eq!(e1.value, e2.value, "bitmask switch mismatch at x={x}");
        }
    }
}
