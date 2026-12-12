use super::*;
use crate::reducers::{emit_scalar_const, intern_u64};
use kfrc_body::{FunctionAbi, RecordedTypes, SizeAlign, TypeShape};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{CalleeDecl, InstRec, StackSlotDecl, Terminator, ValueFact};

#[test]
fn only_forward_complete_unobserved_register_results() {
    let mut types = RecordedTypes::new();
    let abi = FunctionAbi {
        args: vec![],
        ret: PassMode::Ignore,
        c_variadic: false,
    };
    let void = types.intern_shape(TypeShape::Unit);
    let mut f = Function::new("relay", abi, void, types);
    let word = intern_u64(&mut f);
    let record = f.types.intern(
        TypeShape::Array {
            element: word,
            length: 3,
        },
        Some(SizeAlign { size: 24, align: 8 }),
    );
    let ptr = f
        .types
        .intern_shape(TypeShape::PlaceAddress { pointee: record });
    let bb = f.new_block();
    let local = |f: &mut Function| {
        let alias = AliasDomain::local(f.slots.len() as u32);
        let slot = f.add_slot(StackSlotDecl {
            ty: record,
            size: 24,
            align: 8,
            alias,
            is_indirect_ret: false,
        });
        f.append_inst(
            bb,
            InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
            ptr,
            ValueFact::NonNull,
        )
    };
    let src = local(&mut f);
    let decl = f.add_callee(CalleeDecl {
        symbol: "make_record".into(),
        calling_conv: CallingConv::WideMultiRegReturn { gprs: 3, xmms: 0 },
        abi: FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        atomic_kind: None,
    });
    let (a, b) = f.push_extra(&[src.0]);
    let call = f.append_inst(
        bb,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, decl.0, a, b),
        ptr,
        ValueFact::Unknown,
    );
    let dst = local(&mut f);
    let n = emit_scalar_const(&mut f, bb, 24, word);
    let (a, b) = f.push_extra(&[dst.0, src.0, n.0]);
    let copy = f.append_inst(
        bb,
        InstRec::new(Opcode::CopyBytes, AliasDomain::local(1), 1, a, b),
        void,
        ValueFact::Unknown,
    );
    f.set_term(bb, Terminator::Return(None));
    let mut sysv = f.clone();
    sysv.callees[0].calling_conv = CallingConv::SysV;
    let mut partial = f.clone();
    let short = emit_scalar_const(&mut partial, bb, 16, word);
    partial.blocks[0].insts.rotate_right(1);
    partial.set_extra_arg(a as usize + 2, short.0);
    let mut observed = f.clone();
    observed.append_inst(
        bb,
        InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, src.0, 0),
        ptr,
        ValueFact::Unknown,
    );
    let mut alias = f.clone();
    alias.append_inst(bb, alias.inst(src), ptr, ValueFact::NonNull);
    let mut barrier = f.clone();
    barrier.append_inst(
        bb,
        InstRec::new(Opcode::StorageDead, AliasDomain::NONE, 0, 0, 0),
        void,
        ValueFact::Unknown,
    );
    barrier.blocks[0].insts[4..].rotate_right(1);
    for mut blocked in [sysv, partial, observed, alias, barrier] {
        forward(&mut blocked);
        assert!(!blocked.inst(copy).is_dead());
    }
    forward(&mut f);
    assert!(f.inst(copy).is_dead());
    assert!(f.inst(src).is_dead());
    let r = f.inst(call);
    assert_eq!(f.extra_slice(r.a, r.b), [dst.0]);
    kfrc_cfg_ir::verify::verify_function(&f).unwrap();
}
