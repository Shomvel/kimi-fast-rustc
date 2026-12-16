use super::*;
use kfrc_body::{IntegerWidth, RecordedTypes, SizeAlign};
use kfrc_cfg_ir::{
    alias::AliasDomain,
    ir::{InstRec, encode_cast, inst_flags},
};

#[test]
fn only_unobserved_halves_of_unpinned_pairs_can_disappear() {
    for pinned in [false, true] {
        for mask in 1..=3 {
            for via_cast in [false, true] {
                let mut types = RecordedTypes::new();
                let word = types.intern_shape(TypeShape::Int {
                    width: IntegerWidth::W64,
                    signed: false,
                });
                let [a, b] = ["a", "b"].map(|name| {
                    types.intern(
                        TypeShape::Adt { name: name.into() },
                        Some(SizeAlign { size: 16, align: 8 }),
                    )
                });
                let ptr = types.intern_shape(TypeShape::PlaceAddress { pointee: a });
                let mut f = Function::new(
                    "read_pair",
                    FunctionAbi::direct(1),
                    word,
                    types,
                );
                let src = f.add_param(ptr, ValueFact::NonNull, 16);
                let bb = f.new_block();
                let mut load = InstRec::load(AliasDomain::SHARED_UNKNOWN, src, 0);
                if pinned {
                    load.flags |= inst_flags::PINNED;
                }
                let mut pair = f.emit(bb, load, a);
                let none = AliasDomain::NONE;
                if via_cast {
                    pair = f.emit(
                        bb,
                        InstRec::new(Opcode::Cast, none, encode_cast(CastKind::Transmute), pair.0, 0),
                        b,
                    );
                }
                let mut result = None::<ValueId>;
                for lane in 0..2 {
                    if mask & (1 << lane) != 0 {
                        let val =
                            f.emit(bb, InstRec::new(Opcode::ExtractWord, none, lane, pair.0, 0), word);
                        result = Some(if let Some(prev) = result {
                            f.emit_binop(bb, BinaryOp::BitXor, prev, val, word)
                        } else {
                            val
                        });
                    }
                }
                f.set_term(bb, Terminator::Return(result));
                f.recompute_uses();
                let machine = select_instructions(&LirFunction::try_seal(f).unwrap());
                let loads: Vec<_> = machine
                    .blocks
                    .iter()
                    .flat_map(|b| &b.insts)
                    .filter_map(|op| {
                        if let MInst::Load { mem, bytes: 8, .. } = op {
                            Some(mem.disp)
                        } else {
                            None
                        }
                    })
                    .collect();
                let expected = match (pinned, mask) {
                    (false, 1) => vec![0],
                    (false, 2) => vec![8],
                    _ => vec![0, 8],
                };
                assert_eq!(
                    loads, expected,
                    "pinned={pinned}, mask={mask}, cast={via_cast}"
                );
            }
        }
    }
}
