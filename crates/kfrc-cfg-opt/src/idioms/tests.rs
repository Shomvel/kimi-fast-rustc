use super::*;
use crate::memcpyopt::run_straight_line_overwrite_dse;
use crate::reducers::emit_scalar_const;
use kfrc_body::{FunctionAbi, Mutability, PassMode, RecordedTypes};
use kfrc_cfg_ir::{
    eval::{EvalValue, eval_function},
    ir::{StackSlotDecl, Terminator, encode_cast},
    verify::verify_function,
};

fn sample(reader: AliasDomain, writer: AliasDomain, same_slot: bool) -> Function {
    let mut types = RecordedTypes::new();
    let [byte, word] = [(IntegerWidth::W8, 1), (IntegerWidth::W16, 2)].map(|(width, size)| {
        types.intern(
            TypeShape::Int {
                width,
                signed: false,
            },
            Some(SizeAlign { size, align: size }),
        )
    });
    let ptr = types.intern(
        TypeShape::RawPointer {
            pointee: byte,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let unit = types.intern_shape(TypeShape::Unit);
    let mut f = Function::new(
        "between_reads",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        word,
        types,
    );
    let input = f.add_param(byte, ValueFact::Unknown, 0);
    let bb = f.new_block();
    let [src, other] = [0, 1].map(|i| {
        let alias = AliasDomain::local(i);
        let s = f.add_slot(StackSlotDecl {
            ty: word,
            size: 2,
            align: 2,
            alias,
            is_indirect_ret: false,
        });
        f.append_inst(
            bb,
            InstRec::new(Opcode::SlotAddr, alias, s.0, 0, 0),
            ptr,
            ValueFact::NonNull,
        )
    });
    let two = emit_scalar_const(&mut f, bb, 2, byte);
    let nine = emit_scalar_const(&mut f, bb, 9, byte);
    let shift = emit_scalar_const(&mut f, bb, 8, word);
    let store = |f: &mut Function, ptr: ValueId, off, val: ValueId| {
        let r = InstRec::new(Opcode::Store, writer, off, ptr.0, val.0);
        f.append_inst(bb, r, unit, ValueFact::Unknown);
    };
    let read = |f: &mut Function, off| {
        let r = InstRec::new(Opcode::Load, reader, off, src.0, 0);
        let v = f.append_inst(bb, r, byte, ValueFact::Unknown);
        let r = InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            encode_cast(CastKind::IntToInt),
            v.0,
            0,
        );
        f.append_inst(bb, r, word, ValueFact::Unknown)
    };
    store(&mut f, src, 0, input);
    store(&mut f, src, 1, two);
    let low = read(&mut f, 0);
    store(&mut f, if same_slot { src } else { other }, 0, nine);
    let high = read(&mut f, 1);
    let top = f.append_inst(
        bb,
        InstRec::binop(BinaryOp::Shl, false, high.0, shift.0),
        word,
        ValueFact::Unknown,
    );
    let result = f.append_inst(
        bb,
        InstRec::binop(BinaryOp::BitOr, false, low.0, top.0),
        word,
        ValueFact::Unknown,
    );
    f.set_term(bb, Terminator::Return(Some(result)));
    f.analyze_cfg_and_uses();
    f
}

#[test]
fn byte_reads_respect_ordering_and_slot_lifetimes() {
    let f = sample(AliasDomain::NONE, AliasDomain::NONE, false);
    let loads: Vec<_> = f.blocks[0]
        .insts
        .iter()
        .copied()
        .filter(|&v| f.inst(v).op == Opcode::Load)
        .collect();
    assert_eq!(loads.len(), 2);
    for v in f.blocks[0].insts.iter().copied().filter(|&v| {
        matches!(f.inst(v).op, Opcode::Load | Opcode::Cast | Opcode::BinOp)
    }) {
        let mut pinned = f.clone();
        pinned.inst_mut(v).flags |= kfrc_cfg_ir::ir::inst_flags::PINNED;
        assert_eq!(run_endian_combine(&mut pinned).endian_loads_combined, 0);
        assert!(pinned.inst(v).is_pinned());
    }
    for op in [Opcode::StorageDead, Opcode::StorageLive, Opcode::Opaque] {
        let mut g = f.clone();
        let r = InstRec::new(op, AliasDomain::NONE, 0, g.inst(loads[0]).a, 0);
        let unit = g.types.intern_shape(TypeShape::Unit);
        let barrier = g.alloc_inst(r, unit, ValueFact::Unknown);
        let block = &mut g.blocks[0].insts;
        let mid = block.iter().position(|v| *v == loads[1]).unwrap();
        block.insert(mid, barrier);
        assert_eq!(run_endian_combine(&mut g).endian_loads_combined, 0);
    }
}

#[test]
fn preserve_reads_between_overwrites_after_pointer_substitution() {
    let local = AliasDomain::local(0);
    for raw in [AliasDomain::SHARED_UNKNOWN, AliasDomain::NONE] {
        for (reader, writer, same) in [
            (local, raw, true),
            (raw, local, true),
            (raw, raw, true),
            (local, raw, false),
        ] {
            let before = sample(reader, writer, same);
            let mut merged = before.clone();
            assert_eq!(
                run_endian_combine(&mut merged).endian_loads_combined,
                u32::from(!same)
            );
            let mut dse = before.clone();
            assert_eq!(run_straight_line_overwrite_dse(&mut dse), 0);
            for f in [&before, &merged, &dse] {
                verify_function(f).unwrap();
                for x in 0..=255 {
                    let result =
                        eval_function(f, &[EvalValue::Scalar(x)], &Default::default()).unwrap();
                    assert_eq!(result.value, EvalValue::Scalar(0x200 + x));
                }
            }
        }
    }
}
