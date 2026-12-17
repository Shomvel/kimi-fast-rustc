//! A low-frequency preheader can dominate a hot use of a virtual pair.
use kfrc_body::{
    BinaryOp, FunctionAbi, IntegerWidth, RecordedTypes, SizeAlign, TypeShape,
};
use kfrc_cfg_ir::{
    LirFunction,
    ir::{Function, InstRec, JumpTarget, Terminator, ValueFact},
};
use kfrc_cfg_x64::{encode::eval_machine, isel::select_instructions, regalloc::allocate_registers};

#[test]
fn pair_bindings_survive_every_cold_partition() {
    let mut types = RecordedTypes::new();
    let word = types.intern_int(IntegerWidth::W64, false);
    let pair = types.intern(
        TypeShape::Tuple(vec![word, word]),
        Some(SizeAlign { size: 16, align: 8 }),
    );
    let abi = FunctionAbi::direct(2);
    let mut f = Function::new("cold_alias", abi, word, types);
    let [a, b] = [(); 2].map(|_| f.add_param(word, ValueFact::Unknown, 0));
    let [entry, consumer, producer] = [(); 3].map(|_| f.new_block());
    let goto = |block| {
        Terminator::Goto(JumpTarget::empty(block))
    };
    f.set_term(entry, goto(producer));
    let words = f.emit(producer, InstRec::pack_words(b, a), pair);
    f.set_term(producer, goto(consumer));
    let [lo, hi] = [0, 1].map(|lane| {
        f.emit(consumer, InstRec::extract_word(words, lane), word)
    });
    let diff = f.emit_binop(consumer, BinaryOp::Sub, lo, hi, word);
    f.set_term(consumer, Terminator::Return(Some(diff)));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();
    for hint in [true, false] {
        for mask in 0..8 {
            let mut f = f.clone();
            for (i, block) in f.blocks.iter_mut().enumerate() {
                let cold = mask & (1 << i) != 0;
                block.cold_path_hint = cold && hint;
                block.is_cold = cold && !hint;
            }
            let mut machine = select_instructions(&LirFunction::try_seal(f).unwrap());
            allocate_registers(&mut machine);
            for (x, y) in [(17, 29), (u64::MAX, 1 << 45)] {
                assert_eq!(
                    eval_machine(&machine, &[x, y]).unwrap().0,
                    y.wrapping_sub(x),
                    "mask={mask} hint={hint}"
                );
            }
        }
    }
}
