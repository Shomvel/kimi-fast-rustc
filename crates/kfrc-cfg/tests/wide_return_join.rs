use kfrc_body::{
    BinaryOp, FunctionAbi, IntegerWidth, RecordedTypes, SizeAlign, TypeShape,
};
use kfrc_cfg_ir::{
    LirFunction,
    alias::AliasDomain,
    ir::{
        CallingConv, Function, JumpTarget, Terminator,
        ValueFact,
    },
};
use kfrc_cfg_opt::lowering::post_lir::run_post_lir;
use kfrc_cfg_x64::{
    eval::eval_machine,
    isel::{MInst, select_instructions},
    regalloc::allocate_registers_with_ipra,
};

#[test]
fn wide_return_join_keeps_the_tag_and_omits_the_private_buffer() {
    let mut types = RecordedTypes::new();
    let word = types.intern_int(IntegerWidth::W64, false);
    let body = types.intern(
        TypeShape::Array {
            element: word,
            length: 6,
        },
        Some(SizeAlign { size: 48, align: 8 }),
    );
    let ptr = types.intern_shape(TypeShape::PlaceAddress { pointee: body });
    let abi = FunctionAbi::direct(2);
    let mut f = Function::new("wide_join", abi, ptr, types);
    f.calling_conv = CallingConv::WideMultiRegReturn { gprs: 6, xmms: 0 };
    let dst = f.add_param(ptr, ValueFact::NonNull, 48);
    let arg = f.add_param(word, ValueFact::Unknown, 8);
    let [entry, ok, err, join] = [(); 4].map(|_| f.new_block());
    let tag = f.emit_scalar(entry, 7, word);
    let cond = f.emit_binop(entry, BinaryOp::Lt, arg, tag, word);
    let edge = |block| JumpTarget::empty(block);
    f.set_term(entry, Terminator::branch(cond, edge(ok), edge(err)));
    for (bb, val, count) in [(ok, tag, 1), (err, arg, 6)] {
        for k in 0..count {
            f.emit_store(bb, AliasDomain::SHARED_UNKNOWN, dst, k * 8, val, word);
        }
        f.set_term(bb, Terminator::Goto(edge(join)));
    }
    f.set_term(join, Terminator::Return(Some(dst)));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();
    run_post_lir(&mut f, true);
    let mut mf = select_instructions(&LirFunction::try_seal(f).unwrap());
    assert_eq!(mf.local_frame_bytes, 0);
    let mut lanes: Vec<_> = mf
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter_map(|i| match i {
            MInst::Ret { ret_regs, .. } => Some(ret_regs.len()),
            _ => None,
        })
        .collect();
    lanes.sort_unstable();
    assert_eq!(lanes, [1, 6]);
    allocate_registers_with_ipra(&mut mf, None);
    for arg in [0, 6, 7, 8, 1 << 63, u64::MAX] {
        assert_eq!(eval_machine(&mf, &[arg]).unwrap().0, arg.max(7));
    }
}
