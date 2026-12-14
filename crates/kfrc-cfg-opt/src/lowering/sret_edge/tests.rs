use super::*;
use kfrc_body::{CastKind, FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign, TyId};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::eval::{EvalValue, eval_function};
use kfrc_cfg_ir::ir::{
    CalleeDecl, CallingConv, ConstData, InstRec, StackSlotDecl, ValueFact, encode_cast, inst_flags,
};
use kfrc_cfg_ir::verify::verify_function;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Case {
    Normal,
    Overwrite,
    Pinned,
    WrongShift,
    Overlap,
    DifferentKey,
    LaterUse,
    SharedTarget,
}

fn emit(f: &mut Function, bb: BlockId, rec: InstRec, ty: TyId) -> ValueId {
    f.append_inst(bb, rec, ty, ValueFact::Unknown)
}

fn literal(f: &mut Function, bb: BlockId, ty: TyId, value: u64) -> ValueId {
    let n = f.add_const(ConstData::Scalar(value.into()));
    emit(
        f,
        bb,
        InstRec::new(Opcode::Const, AliasDomain::NONE, n.0, 0, 0),
        ty,
    )
}

fn edge(f: &mut Function, block: BlockId, args: &[ValueId]) -> JumpTarget {
    JumpTarget {
        block,
        args: f.push_edge_args(args),
    }
}

fn extend(f: &mut Function, bb: BlockId, v: ValueId, ty: TyId) -> ValueId {
    emit(
        f,
        bb,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            encode_cast(CastKind::IntToInt),
            v.0,
            0,
        ),
        ty,
    )
}

fn pack(
    f: &mut Function,
    bb: BlockId,
    lanes: &[ValueId],
    widths: [TyId; 3],
    case: Case,
) -> ValueId {
    let mut low = lanes[0];
    for ((high, dst), mut bits) in lanes[1..].iter().zip(widths).zip([8, 16, 32]) {
        if case == Case::WrongShift && bits == 8 {
            bits = 7;
        }
        let a = extend(f, bb, low, dst);
        let b = extend(f, bb, *high, dst);
        let n = literal(f, bb, dst, bits);
        let hi = emit(f, bb, InstRec::binop(BinaryOp::Shl, false, b.0, n.0), dst);
        low = emit(
            f,
            bb,
            InstRec::binop(BinaryOp::BitOr, false, a.0, hi.0),
            dst,
        );
    }
    low
}

// Model both the pack-before-join and pack-after-join shapes. The callee
// writes a real tag and payload through its caller's return pointer.
fn check(before: bool, case: Case) {
    use IntegerWidth::*;
    let mut types = RecordedTypes::new();
    let size = |size, align| Some(SizeAlign { size, align });
    let [byte, half, word, wide, usize_ty] = [W8, W16, W32, W64, Pointer].map(|width| {
        let n = u64::from(width.bits(64) / 8);
        types.intern(
            TypeShape::Int {
                width,
                signed: false,
            },
            size(n, n),
        )
    });
    let aggregate = types.intern(
        TypeShape::Adt {
            name: "Result".into(),
        },
        size(16, 8),
    );
    let ptr = types.intern(TypeShape::PlaceAddress { pointee: aggregate }, size(8, 8));
    let unit = types.intern(TypeShape::Unit, size(0, 1));
    let bit = types.intern(TypeShape::Bool, size(1, 1));
    let abi = |count| FunctionAbi {
        args: vec![PassMode::Direct; count],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut callee = Function::new("write_result", abi(3), ptr, types.clone());
    let [out, tag, data] = [ptr, wide, wide].map(|ty| callee.add_param(ty, ValueFact::Unknown, 0));
    let start = callee.new_block();
    for (offset, v) in [(0, tag), (8, data)] {
        emit(
            &mut callee,
            start,
            InstRec::new(
                Opcode::Store,
                AliasDomain::SHARED_UNKNOWN,
                offset,
                out.0,
                v.0,
            ),
            unit,
        );
    }
    callee.set_term(start, Terminator::Return(Some(out)));
    verify_function(&callee).unwrap();
    let callees = [("write_result".to_owned(), &callee)].into_iter().collect();
    let mut f = Function::new("unpack", abi(2), wide, types);
    let [tag_arg, data_arg] = std::array::from_fn(|_| f.add_param(wide, ValueFact::Unknown, 0));
    let [head, short, join, yes, no] = std::array::from_fn(|_| f.new_block());
    let local = AliasDomain::local(0);
    let none = AliasDomain::NONE;
    let slot = f.add_slot(StackSlotDecl {
        ty: aggregate,
        size: 16,
        align: 8,
        alias: local,
        is_indirect_ret: false,
    });
    let callee_id = f.add_callee(CalleeDecl {
        symbol: "write_result".into(),
        abi: abi(3),
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let key = literal(&mut f, head, usize_ty, 4);
    let second = if case == Case::DifferentKey {
        literal(&mut f, head, usize_ty, 5)
    } else {
        key
    };
    emit(
        &mut f,
        head,
        InstRec::new(Opcode::StorageLive, local, slot.0, 0, 0),
        unit,
    );
    let addr = emit(
        &mut f,
        head,
        InstRec::new(Opcode::SlotAddr, local, slot.0, 0, 0),
        ptr,
    );
    let (args, len) = f.push_extra(&[addr.0, tag_arg.0, data_arg.0]);
    emit(
        &mut f,
        head,
        InstRec::new(Opcode::Call, none, callee_id.0, args, len),
        ptr,
    );
    let [tag, lo, hi, mid, top] =
        [(0, wide), (8, byte), (9, byte), (10, half), (12, word)].map(|(offset, ty)| {
            emit(
                &mut f,
                head,
                InstRec::new(Opcode::Load, local, offset, addr.0, 0),
                ty,
            )
        });
    match case {
        Case::Overwrite => {
            emit(
                &mut f,
                head,
                InstRec::new(Opcode::Store, local, 8, addr.0, tag.0),
                unit,
            );
        }
        Case::Pinned => f.inst_mut(hi).flags |= inst_flags::PINNED,
        Case::Overlap => f.inst_mut(hi).aux = 8,
        _ => {}
    }
    let cond = emit(
        &mut f,
        head,
        InstRec::binop(BinaryOp::Eq, false, tag.0, key.0),
        bit,
    );
    let joined_tag = f.add_block_param(join, wide);
    let joined_lo = f.add_block_param(join, byte);
    let eq_tag = literal(&mut f, short, wide, 4);
    let widths = [half, word, wide];
    let (other, full, packed) = if before {
        let from = f.new_block();
        let packed = pack(&mut f, from, &[lo, hi, mid, top], widths, case);
        let full = f.add_block_param(join, wide);
        let zero = literal(&mut f, short, wide, 0);
        let eq = edge(&mut f, join, &[eq_tag, lo, zero]);
        let ne = edge(&mut f, join, &[tag, lo, packed]);
        f.set_term(short, Terminator::Goto(eq));
        f.set_term(from, Terminator::Goto(ne));
        (edge(&mut f, from, &[]), full, packed)
    } else {
        let [h, m, t] = [byte, half, word].map(|ty| f.add_block_param(join, ty));
        let [z1, z2, z4] = [byte, half, word].map(|ty| literal(&mut f, short, ty, 0));
        let eq = edge(&mut f, join, &[eq_tag, lo, z1, z2, z4]);
        f.set_term(short, Terminator::Goto(eq));
        let packed = pack(&mut f, no, &[joined_lo, h, m, t], widths, case);
        (edge(&mut f, join, &[tag, lo, hi, mid, top]), packed, packed)
    };
    let then_target = edge(&mut f, short, &[]);
    f.set_term(
        head,
        Terminator::Branch {
            cond,
            then_target,
            else_target: other,
        },
    );
    emit(
        &mut f,
        join,
        InstRec::new(Opcode::StorageDead, local, slot.0, 0, 0),
        unit,
    );
    let cond = emit(
        &mut f,
        join,
        InstRec::binop(BinaryOp::Ne, false, second.0, joined_tag.0),
        bit,
    );
    let then_target = edge(&mut f, no, &[]);
    let else_target = edge(&mut f, yes, &[]);
    f.set_term(
        join,
        Terminator::Branch {
            cond,
            then_target,
            else_target,
        },
    );
    let answer = extend(&mut f, yes, joined_lo, wide);
    if case == Case::SharedTarget {
        f.set_term(yes, Terminator::Goto(then_target));
    } else if case == Case::LaterUse {
        let later = f.new_block();
        let next = edge(&mut f, later, &[]);
        f.set_term(yes, Terminator::Goto(next));
        f.set_term(later, Terminator::Return(Some(joined_tag)));
    } else {
        f.set_term(yes, Terminator::Return(Some(answer)));
    }
    f.set_term(no, Terminator::Return(Some(full)));
    verify_function(&f).unwrap();
    let original = f.clone();
    retest::thread(&mut f);
    verify_function(&f).unwrap();
    let threading = matches!(case, Case::Normal | Case::WrongShift | Case::Overlap);
    assert_eq!(
        matches!(f.blocks[join.index()].term, Terminator::Goto(_)),
        threading,
        "{case:?}"
    );
    word::fold(&mut f);
    verify_function(&f).unwrap();
    assert_eq!(
        f.inst(packed).op == Opcode::Load,
        case == Case::Normal,
        "{case:?}"
    );
    if case == Case::Normal {
        assert_eq!(f.inst(packed).aux, 8);
        assert_eq!(
            f.blocks[if before { other.block } else { no }.index()].insts[0],
            packed
        );
        assert_eq!(
            f.insts()
                .iter()
                .filter(|r| !r.is_dead() && r.op == Opcode::StorageDead)
                .count(),
            2
        );
    }
    crate::lowering::post_lir::lir_cleanup(&mut f);
    verify_function(&f).unwrap();
    for tag in [0, 4, 5, u64::MAX] {
        for payload in [0, 0x0123_4567_89ab_cdef, 0xfede_bc9a_7856_3412, u64::MAX] {
            let args = [tag, payload].map(EvalValue::Scalar);
            let expected = eval_function(&original, &args, &callees).unwrap();
            let actual = eval_function(&f, &args, &callees).unwrap();
            assert_eq!(actual.value, expected.value, "{case:?} {args:?}");
            if case == Case::Normal {
                assert_eq!(
                    actual.value,
                    EvalValue::Scalar(if tag == 4 { payload & 255 } else { payload })
                );
                assert_eq!(actual.stats.loads_executed, if tag == 4 { 2 } else { 3 });
            }
        }
    }
}

#[test]
fn keeps_each_return_variant_and_reads_the_full_word_only_where_needed() {
    check(false, Case::Normal);
    check(true, Case::Normal);
}

#[test]
fn declines_inexact_snapshots_joins_and_byte_compositions() {
    for case in [
        Case::Overwrite,
        Case::Pinned,
        Case::Overlap,
        Case::WrongShift,
        Case::DifferentKey,
        Case::LaterUse,
        Case::SharedTarget,
    ] {
        check(false, case);
    }
}
