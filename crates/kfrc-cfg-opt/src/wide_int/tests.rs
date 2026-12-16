use super::*;
use kfrc_body::{FunctionAbi, RecordedTypes};
use kfrc_cfg_ir::ir::Terminator;

#[test]
fn a_stale_count_cannot_resurrect_a_dead_product_or_hide_a_live_one() {
    for live in [true, false] {
        let mut types = RecordedTypes::new();
        let [word, wide] = [IntegerWidth::W64, IntegerWidth::W128].map(|width| {
            types.intern_shape(TypeShape::Int {
                width,
                signed: false,
            })
        });
        let mut f = Function::new(
            "mul",
            FunctionAbi::direct(2),
            word,
            types,
        );
        let bb = f.new_block();
        let [a, b] = [(); 2].map(|_| f.add_param(word, ValueFact::Unknown, 0));
        let [x, y] = [a, b].map(|v| {
            f.emit_cast(bb, CastKind::IntToInt, v, wide)
        });
        let product = f.emit_binop(bb, BinaryOp::Mul, x, y, wide);
        let low = f.emit_binop(bb, BinaryOp::Mul, b, a, word);
        let result = if live {
            let hi = f.emit(bb, InstRec::extract_word(product, 1), word);
            f.emit_binop(bb, BinaryOp::BitXor, hi, low, word)
        } else {
            low
        };
        f.set_term(bb, Terminator::Return(Some(result)));
        f.inst_mut(product).uses = u8::from(!live);
        assert_eq!(reuse_low_products(&mut f), live);
        assert_eq!(f.inst(low).op == Opcode::ExtractWord, live);
    }
}
