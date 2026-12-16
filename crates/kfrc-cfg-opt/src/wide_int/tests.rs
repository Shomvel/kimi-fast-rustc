use super::*;
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_body::{FunctionAbi, PassMode, RecordedTypes};
use kfrc_cfg_ir::ir::{Terminator, encode_cast};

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
            FunctionAbi {
                args: vec![PassMode::Direct; 2],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            word,
            types,
        );
        let bb = f.new_block();
        let [a, b] = [(); 2].map(|_| f.add_param(word, ValueFact::Unknown, 0));
        let [x, y] = [a, b].map(|v| {
            f.append_inst(
                bb,
                InstRec::new(
                    Opcode::Cast,
                    AliasDomain::NONE,
                    encode_cast(CastKind::IntToInt),
                    v.0,
                    0,
                ),
                wide,
                ValueFact::Unknown,
            )
        });
        let product = f.append_inst(
            bb,
            InstRec::binop(BinaryOp::Mul, false, x.0, y.0),
            wide,
            ValueFact::Unknown,
        );
        let low = f.append_inst(
            bb,
            InstRec::binop(BinaryOp::Mul, false, b.0, a.0),
            word,
            ValueFact::Unknown,
        );
        let result = if live {
            let hi = f.append_inst(
                bb,
                InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 1, product.0, 0),
                word,
                ValueFact::Unknown,
            );
            f.append_inst(
                bb,
                InstRec::binop(BinaryOp::BitXor, false, hi.0, low.0),
                word,
                ValueFact::Unknown,
            )
        } else {
            low
        };
        f.set_term(bb, Terminator::Return(Some(result)));
        f.inst_mut(product).uses = u8::from(!live);
        assert_eq!(reuse_low_products(&mut f), live);
        assert_eq!(f.inst(low).op == Opcode::ExtractWord, live);
    }
}
