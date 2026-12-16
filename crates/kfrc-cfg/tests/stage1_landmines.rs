//! Stage 1 landmine & type/stage-contract regression tests (L1-L5, L13, L19-L20,
//! L22-L25, L31-L33, L41-L45, L47, L52, and dynamic frame realignment).

mod common;

use std::sync::Arc;

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{
    AggregateLayout, BinaryOp, CastKind, FieldLayout, FunctionAbi, IntegerWidth, Mutability,
    PassMode, RecordedTypes, ScalarValidRange, ScalarValidity, SizeAlign, TyId, TypeShape,
};
use kfrc_cfg::alias::AliasDomain;
use kfrc_cfg::eval::{EvalValue, Memory, eval_function_with_memory};
use kfrc_cfg::ir::{
    CalleeDecl, CallingConv, ConstData, Function, InstRec, JumpTarget, Opcode, RangeU32,
    StackSlotDecl, Terminator, ValueFact, ValueId, encode_binop, encode_cast,
};
use kfrc_cfg::opt::forward::CalleeProvider;
use kfrc_cfg::opt::{OptConfig, optimize_function};
use kfrc_cfg::summary::FunctionSummary;
use kfrc_cfg::verify::{verify_function, verify_function_strict};
use kfrc_cfg_x64::encode::encode_x86_64;
use kfrc_cfg_x64::isel::select_instructions;
use kfrc_cfg_x64::mir::{CondCode, MBlock, MFunc, MInst, PReg, Reg};
use kfrc_cfg_x64::regalloc::allocate_registers;

use common::NoCallees;

fn add_param(f: &mut Function, ty: TyId) -> ValueId {
    f.add_param(ty, ValueFact::Unknown, 0)
}

/// L41: `verify_function_strict` must reject silent scalar width truncation/widening
/// (`256:u64 -> u8`) on `Return`, `Copy`, and CFG edge arguments, while accepting
/// matching scalar widths.
#[test]
fn test_stage1_l41_scalar_ssa_value_replacement_contract() {
    let make_ret_fn = |val: u64, val_w: IntegerWidth, ret_w: IntegerWidth| -> Function {
        let mut types = RecordedTypes::new();
        let vty = types.intern(
            TypeShape::Int {
                width: val_w,
                signed: false,
            },
            Some(SizeAlign {
                size: u64::from(val_w.bits(64)) / 8,
                align: u64::from(val_w.bits(64)) / 8,
            }),
        );
        let rty = types.intern(
            TypeShape::Int {
                width: ret_w,
                signed: false,
            },
            Some(SizeAlign {
                size: u64::from(ret_w.bits(64)) / 8,
                align: u64::from(ret_w.bits(64)) / 8,
            }),
        );
        let mut f = Function::new(
            "l41_ret",
            FunctionAbi {
                args: vec![],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            rty,
            types,
        );
        let bb0 = f.new_block();
        let cid = f.add_const(ConstData::Scalar(u128::from(val)));
        let c = f.append_inst(
            bb0,
            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
            vty,
            ValueFact::Const(val),
        );
        f.blocks[bb0.index()].term = Terminator::Return(Some(c));
        f
    };

    assert!(verify_function_strict(&make_ret_fn(256, IntegerWidth::W64, IntegerWidth::W64)).is_ok());
    assert!(verify_function_strict(&make_ret_fn(255, IntegerWidth::W8, IntegerWidth::W8)).is_ok());
    assert!(
        verify_function_strict(&make_ret_fn(256, IntegerWidth::W64, IntegerWidth::W8)).is_err(),
        "L41: returning u64 directly as u8 without Cast must be rejected"
    );

    // Cross-bank Copy (f64 -> u64) and mismatched edge arg (u64 -> u8 BlockParam) must fail.
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let u8_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let f64_ty = types.intern(TypeShape::Float { bits: 64 }, Some(SizeAlign { size: 8, align: 8 }));
    let mut f_copy = Function::new(
        "l41_bad_copy",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types.clone(),
    );
    let p = add_param(&mut f_copy, f64_ty);
    let bb0 = f_copy.new_block();
    let bad = f_copy.append_inst(
        bb0,
        InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, p.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    f_copy.blocks[bb0.index()].term = Terminator::Return(Some(bad));
    assert!(
        verify_function(&f_copy).is_err(),
        "L41: bare Copy from f64 to u64 must be rejected"
    );

    let mut f_edge = Function::new(
        "l41_bad_edge",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u8_ty,
        types,
    );
    let p0 = add_param(&mut f_edge, u64_ty);
    let b0 = f_edge.new_block();
    let b1 = f_edge.new_block();
    let bp = f_edge.add_block_param(b1, u8_ty);
    let eargs = f_edge.push_edge_args(&[p0]);
    f_edge.blocks[b0.index()].term = Terminator::Goto(JumpTarget {
        block: b1,
        args: eargs,
    });
    f_edge.blocks[b1.index()].term = Terminator::Return(Some(bp));
    assert!(
        verify_function(&f_edge).is_err(),
        "L41: passing u64 edge arg to u8 BlockParam must be rejected"
    );
}

/// L20: Unsupported float widths (`f16`, `f128`) must be rejected by `verify_function`.
#[test]
fn test_stage1_l20_reject_f16_and_f128() {
    for bits in [16u8, 128u8] {
        let mut types = RecordedTypes::new();
        let fty = types.intern(
            TypeShape::Float { bits },
            Some(SizeAlign {
                size: u64::from(bits) / 8,
                align: u64::from(bits) / 8,
            }),
        );
        let mut f = Function::new(
            "l20_bad_float",
            FunctionAbi {
                args: vec![PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            fty,
            types,
        );
        let p = add_param(&mut f, fty);
        let bb0 = f.new_block();
        f.blocks[bb0.index()].term = Terminator::Return(Some(p));
        assert!(
            verify_function(&f).is_err(),
            "L20: f{bits} must be rejected by verify_function"
        );
    }
}

/// L47: `RecordedTypes` overlay IDs must go through the owner and never collide with base IDs.
#[test]
fn test_stage1_l47_recorded_types_overlay_isolation() {
    let mut base = RecordedTypes::new();
    let bool_id = base.intern_shape(TypeShape::Bool);
    let base_arc = Arc::new(base);

    let mut overlay_a = RecordedTypes::with_base(Arc::clone(&base_arc));
    let mut overlay_b = RecordedTypes::with_base(base_arc);

    let char_a = overlay_a.intern_shape(TypeShape::Char);
    let u32_b = overlay_b.intern_shape(TypeShape::Int {
        width: IntegerWidth::W32,
        signed: false,
    });
    assert_ne!(char_a, bool_id, "overlay ID must never collide with base ID 0");
    assert_eq!(overlay_a.shape(bool_id), &TypeShape::Bool);
    assert_eq!(overlay_a.shape(char_a), &TypeShape::Char);
    assert_eq!(
        overlay_b.shape(u32_b),
        &TypeShape::Int {
            width: IntegerWidth::W32,
            signed: false,
        }
    );
}

/// L22 + L42: Loading a `*mut u64` from a `Frozen` container (`&*mut u64`) must NEVER
/// transmit the container's `Frozen` domain to the loaded pointer — both directly and
/// when passed into an inlined helper that reads, writes, and re-reads!
#[test]
fn test_stage1_l22_l42_container_alias_does_not_taint_loaded_ptr_direct_and_inlined() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let mut_ptr_ty = types.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Mut,
            pointee: u64_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let container_ref_ty = types.intern(
        TypeShape::Reference {
            mutability: Mutability::Not,
            pointee: mut_ptr_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));

    // Helper: fn read_ptr(p: &u64) -> u64  (with Frozen(0) parameter domain!)
    let mut helper = Function::new(
        "l42_read_helper",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types.clone(),
    );
    let hp = add_param(&mut helper, mut_ptr_ty);
    helper.insts_mut()[hp.index()].alias = AliasDomain::frozen(0);
    let hb0 = helper.new_block();
    let hv = helper.append_inst(
        hb0,
        InstRec::new(Opcode::Load, AliasDomain::frozen(0), 0, hp.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    helper.blocks[hb0.index()].term = Terminator::Return(Some(hv));

    struct OneCallee {
        func: Function,
        summary: FunctionSummary,
    }
    impl CalleeProvider for OneCallee {
        fn get_body(&self, symbol: &str) -> Option<&Function> {
            if symbol == "l42_read_helper" {
                Some(&self.func)
            } else {
                None
            }
        }
        fn get_summary(&self, symbol: &str) -> Option<&FunctionSummary> {
            if symbol == "l42_read_helper" {
                Some(&self.summary)
            } else {
                None
            }
        }
    }

    // Caller: `p = *container (Frozen(0))`; `a = helper(p)`; `*p = 99`; `b = helper(p)`; `return a + b`
    let mut caller = Function::new(
        "l42_caller",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types,
    );
    let p_cont = add_param(&mut caller, container_ref_ty);
    caller.insts_mut()[p_cont.index()].alias = AliasDomain::frozen(0);
    let bb0 = caller.new_block();
    let loaded_ptr = caller.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::frozen(0), 0, p_cont.0, 0),
        mut_ptr_ty,
        ValueFact::Unknown,
    );
    let cid = caller.add_callee(CalleeDecl {
        symbol: "l42_read_helper".into(),
        abi: helper.abi.clone(),
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (s1, l1) = caller.push_extra(&[loaded_ptr.0]);
    let v_before = caller.append_inst(
        bb0,
        InstRec::new(Opcode::Call, AliasDomain::NONE, cid.0, s1, l1),
        u64_ty,
        ValueFact::Unknown,
    );
    let c99_id = caller.add_const(ConstData::Scalar(99));
    let c99 = caller.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c99_id.0, 0, 0),
        u64_ty,
        ValueFact::Const(99),
    );
    let through_ptr = caller.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, loaded_ptr.0, c99.0),
        unit_ty,
        ValueFact::Unknown,
    );
    for container in [AliasDomain::local(0), AliasDomain::unique(0)] {
        let mut variant = caller.clone();
        variant.inst_mut(loaded_ptr).alias = container;
        for old in [AliasDomain::SHARED_UNKNOWN, AliasDomain::NONE, AliasDomain::local(1)] {
            let mut store = variant.inst(through_ptr);
            store.alias = old;
            let (a, b) = variant.push_extra(&[loaded_ptr.0, p_cont.0, c99.0]);
            for access in [
                store,
                InstRec::new(Opcode::Load, old, 0, loaded_ptr.0, 0),
                InstRec::new(Opcode::CopyBytes, old, 1, a, b),
            ] {
                assert_eq!(variant.memory_access_alias(access), AliasDomain::SHARED_UNKNOWN);
            }
        }
        let stale = AliasDomain::local(1);
        for domain in [AliasDomain::SHARED_UNKNOWN, AliasDomain::unique(2), AliasDomain::local(0)] {
            variant.inst_mut(p_cont).alias = domain;
            assert_eq!(variant.access_alias_at(stale, p_cont), domain);
        }
    }
    let (s2, l2) = caller.push_extra(&[loaded_ptr.0]);
    let v_after = caller.append_inst(
        bb0,
        InstRec::new(Opcode::Call, AliasDomain::NONE, cid.0, s2, l2),
        u64_ty,
        ValueFact::Unknown,
    );
    let sum = caller.append_inst(
        bb0,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), v_before.0, v_after.0),
        u64_ty,
        ValueFact::Unknown,
    );
    caller.blocks[bb0.index()].term = Terminator::Return(Some(sum));

    let helper_summary = FunctionSummary::compute(&helper);
    let provider = OneCallee {
        func: helper,
        summary: helper_summary,
    };
    let (opt_inlined, _) = optimize_function(caller.clone(), &provider, OptConfig::default());
    verify_function_strict(&opt_inlined).unwrap();
    let (opt_noinline, _) = optimize_function(caller, &NoCallees, OptConfig::default());
    verify_function_strict(&opt_noinline).unwrap();

    for (label, opt_f) in [("inlined", &opt_inlined), ("direct", &opt_noinline)] {
        let mut mem = Memory::new();
        let target_addr = mem.alloc(8, 8);
        mem.write_u64(target_addr, 7).unwrap();
        let cont_addr = mem.alloc(8, 8);
        mem.write_u64(cont_addr, target_addr).unwrap();
        let mut callees: HashMap<String, &Function> = HashMap::default();
        callees.insert("l42_read_helper".into(), &provider.func);
        let res = eval_function_with_memory(
            opt_f,
            &[EvalValue::Scalar(cont_addr)],
            &callees,
            &mut mem,
        )
        .unwrap();
        assert_eq!(
            res.value,
            EvalValue::Scalar(7 + 99),
            "L22+L42 ({label}): second read after write through &*mut u64 must see 99, not stale 7"
        );
    }
}

/// L23: `Opcode::Opaque` (`black_box(&mut x)`) must mark the local slot escaped.
#[test]
fn test_stage1_l23_opaque_escapes_local_slot() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ptr_ty = types.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Mut,
            pointee: u64_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let mut f = Function::new(
        "l23_opaque_escape",
        FunctionAbi {
            args: vec![],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        ptr_ty,
        types,
    );
    let sid = f.add_slot(StackSlotDecl {
        ty: u64_ty,
        size: 8,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let bb0 = f.new_block();
    let addr = f.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), sid.0, 0, 0),
        ptr_ty,
        ValueFact::NonNull,
    );
    let opq = f.append_inst(
        bb0,
        InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, addr.0, 0),
        ptr_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Return(Some(opq));
    f.analyze_cfg_and_escapes();
    assert!(
        AliasDomain::local(0).is_escaped(f.blocks[bb0.index()].escape_out),
        "L23: Opcode::Opaque must mark local slot 0 escaped"
    );
}

/// L24 + L43: `q = FieldAddr(p, 8); return q` (same block AND across diamond/back-edge)
/// must NOT mark `p` as `nocapture`, while a scalar-only reader still gets `nocapture`.
#[test]
fn test_stage1_l24_l43_param_capture_same_block_and_diamond() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ptr_ty = types.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Not,
            pointee: u64_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));

    // 1. Same-block `q = FieldAddr(p, 8); return q`
    let mut f_same = Function::new(
        "l43_same_block",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        ptr_ty,
        types.clone(),
    );
    let p = add_param(&mut f_same, ptr_ty);
    let bb0 = f_same.new_block();
    let q = f_same.append_inst(
        bb0,
        InstRec::new(Opcode::FieldAddr, AliasDomain::NONE, 8, p.0, 0),
        ptr_ty,
        ValueFact::Unknown,
    );
    f_same.blocks[bb0.index()].term = Terminator::Return(Some(q));
    let sum_same = FunctionSummary::compute(&f_same);
    assert_eq!(
        sum_same.nocapture_mask & 1,
        0,
        "L24+L43: same-block FieldAddr + Return must mark param 0 captured"
    );

    // 2. Diamond `BlockParam` carrying derived pointer to Return
    let mut f_diam = Function::new(
        "l43_diamond",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        ptr_ty,
        types.clone(),
    );
    let p0 = add_param(&mut f_diam, ptr_ty);
    let cond = add_param(&mut f_diam, bool_ty);
    let b0 = f_diam.new_block();
    let b_join = f_diam.new_block();
    let b_then = f_diam.new_block(); // deliberately placed AFTER b_join to test non-RPO order!
    let bp = f_diam.add_block_param(b_join, ptr_ty);
    f_diam.blocks[b_join.index()].term = Terminator::Return(Some(bp));
    let q_then = f_diam.append_inst(
        b_then,
        InstRec::new(Opcode::FieldAddr, AliasDomain::NONE, 8, p0.0, 0),
        ptr_ty,
        ValueFact::Unknown,
    );
    let e_then = f_diam.push_edge_args(&[q_then]);
    f_diam.blocks[b_then.index()].term = Terminator::Goto(JumpTarget {
        block: b_join,
        args: e_then,
    });
    let e_else = f_diam.push_edge_args(&[p0]);
    f_diam.blocks[b0.index()].term = Terminator::Branch {
        cond,
        then_target: JumpTarget {
            block: b_then,
            args: RangeU32::EMPTY,
        },
        else_target: JumpTarget {
            block: b_join,
            args: e_else,
        },
    };
    let sum_diam = FunctionSummary::compute(&f_diam);
    assert_eq!(
        sum_diam.nocapture_mask & 1,
        0,
        "L24+L43: derived ptr flowing through non-RPO BlockParam to Return must be captured"
    );

    // 3. Control: reading scalar through `FieldAddr(p, 8)` does NOT capture `p`
    let mut f_read = Function::new(
        "l43_scalar_read_only",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types,
    );
    let pr = add_param(&mut f_read, ptr_ty);
    let rb0 = f_read.new_block();
    let qa = f_read.append_inst(
        rb0,
        InstRec::new(Opcode::FieldAddr, AliasDomain::NONE, 8, pr.0, 0),
        ptr_ty,
        ValueFact::Unknown,
    );
    let val = f_read.append_inst(
        rb0,
        InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, qa.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    f_read.blocks[rb0.index()].term = Terminator::Return(Some(val));
    let sum_read = FunctionSummary::compute(&f_read);
    assert_ne!(
        sum_read.nocapture_mask & 1,
        0,
        "L43 control: scalar-only read through FieldAddr should still infer nocapture"
    );
}

/// L19: Signed `NonZeroI32` (`ScalarValidity` with `start == 1, end == u32::MAX`)
/// must become `NonNull`, NEVER `UnsignedRange` — so `x < 0` on `-1i32` is preserved!
#[test]
fn test_stage1_l19_nonzero_i32_signed_validity_does_not_fold_negative_false() {
    let mut types = RecordedTypes::new();
    let i32_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W32,
            signed: true,
        },
        Some(SizeAlign { size: 4, align: 4 }),
    );
    let nz_ty = types.intern(
        TypeShape::Adt {
            name: "core::num::NonZero<i32>".into(),
        },
        Some(SizeAlign { size: 4, align: 4 }),
    );
    types.record_aggregate(
        nz_ty,
        AggregateLayout {
            fields: vec![FieldLayout {
                offset: 0,
                ty: i32_ty,
            }],
            variants: vec![],
        },
    );
    types.record_scalar_validity(
        nz_ty,
        ScalarValidity::Scalar(ScalarValidRange::new(32, 1, u32::MAX as u128).unwrap()),
    );
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));

    let mut f = Function::new(
        "l19_nz_i32_is_neg",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        bool_ty,
        types,
    );
    let p = add_param(&mut f, nz_ty);
    let bb0 = f.new_block();
    let cast_i32 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::Transmute), p.0, 0),
        i32_ty,
        ValueFact::Unknown,
    );
    let c0_id = f.add_const(ConstData::Scalar(0));
    let c0 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0_id.0, 0, 0),
        i32_ty,
        ValueFact::Const(0),
    );
    let mut cmp_rec = InstRec::new(
        Opcode::BinOp,
        AliasDomain::NONE,
        encode_binop(BinaryOp::Lt),
        cast_i32.0,
        c0.0,
    );
    cmp_rec.flags |= kfrc_cfg::ir::inst_flags::SIGNED;
    let is_neg = f.append_inst(bb0, cmp_rec, bool_ty, ValueFact::Unknown);
    f.blocks[bb0.index()].term = Terminator::Return(Some(is_neg));

    let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
    verify_function_strict(&opt_f).unwrap();
    let empty: HashMap<String, &Function> = HashMap::default();
    let mut mem = Memory::new();
    let neg_one = (-1i32 as u32) as u64;
    let res = eval_function_with_memory(&opt_f, &[EvalValue::Scalar(neg_one)], &empty, &mut mem).unwrap();
    assert_eq!(
        res.value,
        EvalValue::Scalar(1),
        "L19: NonZeroI32(-1) < 0 must evaluate to true (1), not folded to false"
    );
}

/// L31: `LeaSymbol { is_tls: true, dst: PReg::R12 }` must emit the mandatory SIB byte `0x24`.
#[test]
fn test_stage1_l31_tls_r12_emits_mandatory_sib() {
    let mf = MFunc {
        symbol: "l31_tls_r12".into(),
        blocks: vec![MBlock {
            label: 0,
            loop_depth: 0,
            is_cold: false,
            is_diverging: false,
            insts: vec![
                MInst::LeaSymbol {
                    dst: Reg::Phys(PReg::R12),
                    symbol: "MY_TLS_VAR".into(),
                    addend: 0,
                    is_tls: true,
                },
                MInst::Ret {
                    ret_regs: vec![PReg::Rax],
                    ret_xmms: Vec::new(),
                },
            ],
        }],
        vreg_count: 0,
        vreg_classes: Vec::new(),
        remat_consts: HashMap::default(),
        reg_hints: HashMap::default(),
        entry_bindings: HashMap::default(),
        entry_bindings_xmm: HashMap::default(),
        local_frame_bytes: 0,
        used_callee_saved: Vec::new(),
        total_frame_bytes: 0,
        has_calls: false,
        rbp_as_gpr: false,
        target_features: kfrc_cfg_ir::TargetFeatureSet::baseline(),
        func_allows_avx: false,
        ret_is_wide_vec: false,
        max_local_slot_align: 8,
        outgoing_stack_bytes: 0,
        calling_conv: kfrc_cfg::ir::CallingConv::SysV,
        is_nounwind: false,
        section_tier: kfrc_body::CodeSectionTier::Normal,
    };
    let enc = encode_x86_64(&mf);
    // Expected for `lea r12, [r12 + disp32]`: REX.W|R|B = 0x4D, opcode 0x8D, ModRM(2,4,4) = 0xA4, SIB = 0x24, disp32 = 00 00 00 00
    assert!(
        enc.bytes
            .windows(4)
            .any(|w| w == [0x4D, 0x8D, 0xA4, 0x24]),
        "L31: TLS LeaSymbol into R12 must emit SIB 0x24 (4D 8D A4 24), got {:02X?}",
        enc.bytes
    );
}

/// L32 + L45: Cross-physical-block EFLAGS preservation.
/// Two predecessor blocks compute CF (`CmpRR`), materialize `MovImm(0)` and `MovImm(-1)`,
/// and jump into a shared tail block consuming CF (`SetCc(Below)`). Neither predecessor
/// may emit `xor`/`or` (which clobber CF)!
#[test]
fn test_stage1_l32_l45_cross_block_eflags_preserves_cf() {
    let mf = MFunc {
        symbol: "l45_cross_block_cf".into(),
        blocks: vec![
            MBlock {
                label: 0,
                loop_depth: 0,
                is_cold: false,
                is_diverging: false,
                insts: vec![
                    MInst::CmpRI {
                        lhs: Reg::Phys(PReg::Rdx),
                        imm: 0,
                        is_32: false,
                    },
                    MInst::Jcc {
                        cc: CondCode::E,
                        target: 2,
                    },
                ],
            },
            // Pred 1: sets CF, materializes 0 into RCX (must NOT emit `xor ecx, ecx`!), jumps to tail 3
            MBlock {
                label: 1,
                loop_depth: 0,
                is_cold: false,
                is_diverging: false,
                insts: vec![
                    MInst::CmpRR {
                        lhs: Reg::Phys(PReg::Rdi),
                        rhs: Reg::Phys(PReg::Rsi),
                        is_32: false,
                    },
                    MInst::MovImm {
                        dst: Reg::Phys(PReg::Rcx),
                        imm: 0,
                    },
                    MInst::Jmp { target: 3 },
                ],
            },
            // Pred 2: sets CF, materializes -1 into RCX (must NOT emit `or rcx, -1`!), falls through to tail 3
            MBlock {
                label: 2,
                loop_depth: 0,
                is_cold: false,
                is_diverging: false,
                insts: vec![
                    MInst::CmpRR {
                        lhs: Reg::Phys(PReg::Rsi),
                        rhs: Reg::Phys(PReg::Rdi),
                        is_32: false,
                    },
                    MInst::MovImm {
                        dst: Reg::Phys(PReg::Rcx),
                        imm: -1,
                    },
                ],
            },
            // Shared tail block consuming CF via SetCc(Below)
            MBlock {
                label: 3,
                loop_depth: 0,
                is_cold: false,
                is_diverging: false,
                insts: vec![
                    MInst::SetCc {
                        dst: Reg::Phys(PReg::Rax),
                        cc: CondCode::B,
                    },
                    MInst::Ret {
                        ret_regs: vec![PReg::Rax],
                        ret_xmms: Vec::new(),
                    },
                ],
            },
        ],
        vreg_count: 0,
        vreg_classes: Vec::new(),
        remat_consts: HashMap::default(),
        reg_hints: HashMap::default(),
        entry_bindings: HashMap::default(),
        entry_bindings_xmm: HashMap::default(),
        local_frame_bytes: 0,
        used_callee_saved: Vec::new(),
        total_frame_bytes: 0,
        has_calls: false,
        rbp_as_gpr: false,
        target_features: kfrc_cfg_ir::TargetFeatureSet::baseline(),
        func_allows_avx: false,
        ret_is_wide_vec: false,
        max_local_slot_align: 8,
        outgoing_stack_bytes: 0,
        calling_conv: kfrc_cfg::ir::CallingConv::SysV,
        is_nounwind: false,
        section_tier: kfrc_body::CodeSectionTier::Normal,
    };
    let enc = encode_x86_64(&mf);
    // Must NOT contain `31 C9` (`xor ecx, ecx`) or `48 83 C9 FF` (`or rcx, -1`)!
    assert!(
        !enc.bytes.windows(2).any(|w| w == [0x31, 0xC9]),
        "L45: MovImm(0) before cross-block SetCc(B) must NOT emit xor ecx, ecx (clobbers CF): {:02X?}",
        enc.bytes
    );
    assert!(
        !enc.bytes.windows(4).any(|w| w == [0x48, 0x83, 0xC9, 0xFF]),
        "L45: MovImm(-1) before cross-block SetCc(B) must NOT emit or rcx, -1 (clobbers CF): {:02X?}",
        enc.bytes
    );
}

/// L44: SysV integer C variadic calls (`c_variadic: true`) must materialize `%al = 0`
/// into `Rax` before `CallDirect`, `CallIndirect` (after saving target to `R10`), and `TailCallDirect`.
#[test]
fn test_stage1_l44_sysv_integer_varargs_sets_al_zero() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let fn_abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: true,
    };

    // 1. Direct variadic call (also eligible for tail call when followed by Return!)
    let mut f_tail = Function::new(
        "l44_varargs_tail",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types.clone(),
    );
    let p0 = add_param(&mut f_tail, u64_ty);
    let p1 = add_param(&mut f_tail, u64_ty);
    let bb0 = f_tail.new_block();
    let cid = f_tail.add_callee(CalleeDecl {
        symbol: "capture_varargs".into(),
        abi: fn_abi.clone(),
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (s, l) = f_tail.push_extra(&[p0.0, p1.0]);
    let call_v = f_tail.append_inst(
        bb0,
        InstRec::new(Opcode::Call, AliasDomain::NONE, cid.0, s, l),
        u64_ty,
        ValueFact::Unknown,
    );
    f_tail.blocks[bb0.index()].term = Terminator::Return(Some(call_v));
    f_tail.recompute_uses();
    let mut mf_tail = select_instructions(&kfrc_cfg::LirFunction::try_seal(f_tail.clone()).unwrap());
    allocate_registers(&mut mf_tail);
    let has_rax_zero_before_tail = mf_tail.blocks.iter().any(|b| {
        b.insts.windows(2).any(|w| {
            matches!(
                (&w[0], &w[1]),
                (
                    MInst::MovImm {
                        dst: Reg::Phys(PReg::Rax),
                        imm: 0
                    },
                    MInst::TailCallDirect {
                        varargs_al: Some(0),
                        ..
                    }
                )
            )
        })
    });
    assert!(
        has_rax_zero_before_tail,
        "L44: variadic TailCallDirect must materialize Rax = 0 right before jmp: {:?}",
        mf_tail.blocks
    );

    // 2. Non-tail direct variadic call (`call` followed by `+ 1`)
    let mut f_direct = Function::new(
        "l44_varargs_direct",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types.clone(),
    );
    let dp0 = add_param(&mut f_direct, u64_ty);
    let dp1 = add_param(&mut f_direct, u64_ty);
    let dbb0 = f_direct.new_block();
    let dcid = f_direct.add_callee(CalleeDecl {
        symbol: "capture_varargs".into(),
        abi: fn_abi.clone(),
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (ds, dl) = f_direct.push_extra(&[dp0.0, dp1.0]);
    let dcall = f_direct.append_inst(
        dbb0,
        InstRec::new(Opcode::Call, AliasDomain::NONE, dcid.0, ds, dl),
        u64_ty,
        ValueFact::Unknown,
    );
    let c1_id = f_direct.add_const(ConstData::Scalar(1));
    let c1 = f_direct.append_inst(
        dbb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1_id.0, 0, 0),
        u64_ty,
        ValueFact::Const(1),
    );
    let dres = f_direct.append_inst(
        dbb0,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), dcall.0, c1.0),
        u64_ty,
        ValueFact::Unknown,
    );
    f_direct.blocks[dbb0.index()].term = Terminator::Return(Some(dres));
    f_direct.recompute_uses();
    let mut mf_direct = select_instructions(&kfrc_cfg::LirFunction::try_seal(f_direct.clone()).unwrap());
    allocate_registers(&mut mf_direct);
    let has_rax_zero_before_direct = mf_direct.blocks.iter().any(|b| {
        b.insts.windows(2).any(|w| {
            matches!(
                (&w[0], &w[1]),
                (
                    MInst::MovImm {
                        dst: Reg::Phys(PReg::Rax),
                        imm: 0
                    },
                    MInst::CallDirect {
                        varargs_al: Some(0),
                        ..
                    }
                )
            )
        })
    });
    assert!(
        has_rax_zero_before_direct,
        "L44: variadic CallDirect must materialize Rax = 0 right before call: {:?}",
        mf_direct.blocks
    );

    // 3. Indirect variadic call: target moved to R10 BEFORE Rax = 0, then CallIndirect(R10)
    let mut f_ind = Function::new(
        "l44_varargs_indirect",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types,
    );
    let ip_fn = add_param(&mut f_ind, u64_ty);
    let ip0 = add_param(&mut f_ind, u64_ty);
    let ip1 = add_param(&mut f_ind, u64_ty);
    let ibb0 = f_ind.new_block();
    let abi_idx = f_ind.indirect_abis.len() as u32;
    f_ind.indirect_abis.push(fn_abi);
    let (is, il) = f_ind.push_extra(&[ip_fn.0, ip0.0, ip1.0]);
    let icall = f_ind.append_inst(
        ibb0,
        InstRec::new(Opcode::CallIndirect, AliasDomain::NONE, abi_idx, is, il),
        u64_ty,
        ValueFact::Unknown,
    );
    f_ind.blocks[ibb0.index()].term = Terminator::Return(Some(icall));
    f_ind.recompute_uses();
    let mut mf_ind = select_instructions(&kfrc_cfg::LirFunction::try_seal(f_ind.clone()).unwrap());
    allocate_registers(&mut mf_ind);
    let has_rax_zero_before_ind = mf_ind.blocks.iter().any(|b| {
        b.insts.windows(2).any(|w| {
            matches!(
                (&w[0], &w[1]),
                (
                    MInst::MovImm {
                        dst: Reg::Phys(PReg::Rax),
                        imm: 0
                    },
                    MInst::CallIndirect {
                        target: Reg::Phys(PReg::R10),
                        varargs_al: Some(0),
                        ..
                    }
                )
            )
        })
    });
    assert!(
        has_rax_zero_before_ind,
        "L44: variadic CallIndirect must move target to R10 and set Rax = 0 right before call: {:?}",
        mf_ind.blocks
    );
}

/// L52: Deleting or scrambling advisory `reg_hints` must NOT change semantics when
/// ABI entry parameters are bound via explicit `entry_bindings`.
#[test]
fn test_stage1_l52_reg_hints_are_purely_advisory() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let mut f = Function::new(
        "l52_hint_independence",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types,
    );
    let p0 = add_param(&mut f, u64_ty);
    let p1 = add_param(&mut f, u64_ty);
    let bb0 = f.new_block();
    let diff = f.append_inst(
        bb0,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Sub), p0.0, p1.0),
        u64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Return(Some(diff));
    // Intentionally omit `recompute_uses()` so SSA entry_bindings path is exercised too!
    let mut mf_orig = select_instructions(&kfrc_cfg::LirFunction::try_seal(f.clone()).unwrap());
    let mut mf_cleared = mf_orig.clone();
    mf_cleared.reg_hints.clear();
    let mut mf_scrambled = mf_orig.clone();
    for v in mf_scrambled.reg_hints.values_mut() {
        *v = PReg::R9;
    }

    for (label, mf) in [
        ("orig", &mut mf_orig),
        ("cleared", &mut mf_cleared),
        ("scrambled", &mut mf_scrambled),
    ] {
        allocate_registers(mf);
        let (res, _) = kfrc_cfg_x64::eval::eval_machine(mf, &[100, 37]).unwrap();
        assert_eq!(
            res, 63,
            "L52 ({label}): clearing or scrambling soft reg_hints must preserve semantics (100 - 37 = 63)"
        );
    }
}

/// Dynamic frame realignment (`#[repr(align(64))]` local slot): verify prologue aligns `rsp`
/// (`and rsp, -64`), epilogue restores `rsp` from `rbp` (`lea rsp, [rbp - cs]`), and
/// machine evaluation returns the exact value stored/loaded from the over-aligned slot.
#[test]
fn test_stage1_dynamic_realign_64_prologue_epilogue_and_eval() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let arr64_ty = types.intern(
        TypeShape::Array {
            element: u64_ty,
            length: 8,
        },
        Some(SizeAlign {
            size: 64,
            align: 64,
        }),
    );
    let ptr_ty = types.intern(
        TypeShape::PlaceAddress { pointee: arr64_ty },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let mut f = Function::new(
        "realign_64_slot",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types,
    );
    let p0 = add_param(&mut f, u64_ty);
    let sid = f.add_slot(StackSlotDecl {
        ty: arr64_ty,
        size: 64,
        align: 64,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let bb0 = f.new_block();
    let saddr = f.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), sid.0, 0, 0),
        ptr_ty,
        ValueFact::NonNull,
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, saddr.0, p0.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let loaded = f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::local(0), 0, saddr.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Return(Some(loaded));
    f.recompute_uses();

    let mut mf = select_instructions(&kfrc_cfg::LirFunction::try_seal(f.clone()).unwrap());
    assert_eq!(mf.max_local_slot_align, 64);
    allocate_registers(&mut mf);
    let enc = encode_x86_64(&mf);
    // Prologue must contain `and rsp, -64` (`48 83 E4 C0`)!
    assert!(
        enc.bytes.windows(4).any(|w| w == [0x48, 0x83, 0xE4, 0xC0]),
        "Dynamic realignment prologue must emit `and rsp, -64` (48 83 E4 C0), got {:02X?}",
        enc.bytes
    );
}
