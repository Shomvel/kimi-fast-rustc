use kfrc_body::{
    BinaryOp, FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign, TypeShape,
};
use kfrc_cfg_ir::{
    LirFunction,
    alias::AliasDomain,
    ir::{ConstData, Function, InstRec, JumpTarget, Opcode, RangeU32, Terminator, ValueFact},
};
use kfrc_cfg_x64::{
    encode::{encode_x86_64, eval_machine},
    isel::select_instructions,
    mir::{AluOp, MFunc, MInst},
    regalloc::allocate_registers,
};

#[derive(Clone, Copy, Debug)]
enum Form {
    Branch,
    Select,
    Extract,
    RawMask,
}

fn lower(width: IntegerWidth, form: Form, index_mask: Option<u64>) -> MFunc {
    let mut types = RecordedTypes::new();
    let size = u32::from(width.bits(64)) / 8;
    let word = types.intern(
        TypeShape::Int {
            width,
            signed: false,
        },
        Some(SizeAlign {
            size: size.into(),
            align: size.into(),
        }),
    );
    let boolean = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let abi = FunctionAbi {
        args: vec![PassMode::Direct; 2],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("word_bt", abi, word, types);
    let bits = f.add_param(word, ValueFact::Unknown, size);
    let index = f.add_param(word, ValueFact::Unknown, size);
    let b = f.new_block();
    let literal = |f: &mut Function, v: u64| {
        let c = f.add_const(ConstData::Scalar(v.into()));
        f.append_inst(
            b,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
            word,
            ValueFact::Const(v),
        )
    };
    let index = match index_mask {
        Some(mask) => {
            let k = literal(&mut f, mask);
            f.append_inst(
                b,
                InstRec::binop(BinaryOp::BitAnd, false, index.0, k.0),
                word,
                ValueFact::Unknown,
            )
        }
        None => index,
    };
    let one = literal(&mut f, 1);
    let (op, lhs, other) = match form {
        Form::Extract => (BinaryOp::Shr, bits, one),
        _ => (BinaryOp::Shl, one, bits),
    };
    let shifted = f.append_inst(
        b,
        InstRec::binop(op, false, lhs.0, index.0),
        word,
        ValueFact::Unknown,
    );
    let and = f.append_inst(
        b,
        InstRec::binop(BinaryOp::BitAnd, false, other.0, shifted.0),
        word,
        ValueFact::Unknown,
    );
    if matches!(form, Form::Extract | Form::RawMask) {
        f.set_term(b, Terminator::Return(Some(and)));
    } else {
        let zero = literal(&mut f, 0);
        let yes = literal(&mut f, 11);
        let no = literal(&mut f, 22);
        if matches!(form, Form::Branch) {
            let t = f.new_block();
            let e = f.new_block();
            let cond = f.append_inst(
                b,
                InstRec::binop(BinaryOp::Ne, false, and.0, zero.0),
                boolean,
                ValueFact::Unknown,
            );
            f.set_term(
                b,
                Terminator::Branch {
                    cond,
                    then_target: JumpTarget {
                        block: t,
                        args: RangeU32::EMPTY,
                    },
                    else_target: JumpTarget {
                        block: e,
                        args: RangeU32::EMPTY,
                    },
                },
            );
            f.set_term(t, Terminator::Return(Some(yes)));
            f.set_term(e, Terminator::Return(Some(no)));
        } else {
            let cond = f.append_inst(
                b,
                InstRec::binop(BinaryOp::Eq, false, zero.0, and.0),
                boolean,
                ValueFact::Unknown,
            );
            let choice = f.append_inst(
                b,
                InstRec::new(Opcode::Select, AliasDomain::NONE, cond.0, no.0, yes.0),
                word,
                ValueFact::Unknown,
            );
            f.set_term(b, Terminator::Return(Some(choice)));
        }
    }
    f.analyze_cfg_and_escapes();
    f.recompute_uses();
    let mut machine = select_instructions(&LirFunction::try_seal(f).unwrap());
    allocate_registers(&mut machine);
    machine
}

#[test]
fn dynamic_tests_use_word_width_and_keep_non_modulo_masks() {
    for width in [IntegerWidth::W32, IntegerWidth::W64] {
        let wrap = u64::from(width.bits(64)) - 1;
        for form in [Form::Branch, Form::Select, Form::Extract, Form::RawMask] {
            for mask in [None, Some(wrap), Some(15)] {
                let m = lower(width, form, mask);
                let instructions = || m.blocks.iter().flat_map(|b| &b.insts);
                let bt = instructions().find_map(|i| match i {
                    MInst::Bt { is_32, .. } => Some(*is_32),
                    _ => None,
                });
                if matches!(form, Form::RawMask) {
                    assert_eq!(bt, None, "a mask value is not a boolean");
                } else {
                    assert_eq!(bt, Some(wrap == 31), "{width:?} {form:?}");
                    if mask == Some(wrap) {
                        assert!(!instructions().any(|i| matches!(i,
                            MInst::AluRI { op: AluOp::And, imm, .. } if *imm as u64 == wrap
                        )));
                    }
                    let bytes = encode_x86_64(&m).bytes;
                    let pos = bytes.windows(2).position(|w| w == [0x0f, 0xa3]).unwrap();
                    let rex_w = pos > 0 && (0x48..=0x4f).contains(&bytes[pos - 1]);
                    assert_eq!(rex_w, wrap == 63, "{bytes:02x?}");
                    assert_eq!(bytes[pos + 2] & 0xc0, 0xc0, "BT must read a register");
                }
                for bits in [0x8000_0100_0000_0001u64, 0x0000_0001_8000_0002] {
                    for index in [0, 1, 15, 16, 31, 32, 33, 63, 64, 127, 255, u64::MAX] {
                        let n = index & mask.unwrap_or(wrap) & wrap;
                        let hit = (bits >> n) & 1;
                        let expected = match form {
                            Form::RawMask => hit << n,
                            Form::Extract => hit,
                            _ if hit == 1 => 11,
                            _ => 22,
                        };
                        let got = eval_machine(&m, &[bits, index]).unwrap().0;
                        assert_eq!(
                            got, expected,
                            "{width:?} {form:?} {mask:?} {bits:#x} {index}"
                        );
                    }
                }
            }
        }
    }
}
