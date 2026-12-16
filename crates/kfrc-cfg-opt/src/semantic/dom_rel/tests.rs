use super::*;
use crate::forward::{NoCallees, fused_forward_reduce};
use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes, TyId};
use kfrc_cfg_ir::{
    alias::AliasDomain,
    eval::{EvalValue, eval_function},
    ir::{ConstData, InstRec, ValueFact},
    verify::verify_function,
};

fn int(types: &mut RecordedTypes, width: IntegerWidth) -> TyId {
    types.intern_shape(TypeShape::Int {
        width,
        signed: false,
    })
}

fn pair(a: IntegerWidth, b: IntegerWidth) -> (Function, BlockId, ValueId, ValueId) {
    let mut types = RecordedTypes::new();
    let [x, y] = [a, b].map(|width| int(&mut types, width));
    let mut f = Function::new(
        "bound",
        FunctionAbi {
            args: vec![PassMode::Direct; 2],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        x,
        types,
    );
    let bb = f.new_block();
    let [x, y] = [x, y].map(|t| f.add_param(t, ValueFact::Unknown, 0));
    (f, bb, x, y)
}

fn literal(f: &mut Function, bb: BlockId, t: TyId, n: u64) -> ValueId {
    let c = f.add_const(ConstData::Scalar(n.into()));
    f.append_inst(
        bb,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
        t,
        ValueFact::Const(n),
    )
}

#[test]
fn wide_literals_never_alias_their_low_word_in_constant_queries() {
    let (mut f, bb, x, y) = pair(IntegerWidth::W128, IntegerWidth::W64);
    let bits = (1u128 << 100) | 7;
    let id = f.add_const(ConstData::Scalar(bits));
    let wide = f.append_inst(
        bb,
        InstRec::new(Opcode::Const, AliasDomain::NONE, id.0, 0, 0),
        f.ty(x),
        ValueFact::Unknown,
    );
    assert_eq!(ValueFact::from_scalar(bits), ValueFact::Unknown);
    f.set_fact(x, ValueFact::Const(7));
    f.set_fact(y, ValueFact::Const(7));
    assert_eq!(f.scalar_literal(wide), Some(bits));
    assert_eq!(f.scalar_literal(y), None);
    for query in [
        crate::util::const_scalar_of,
        kfrc_cfg_ir::pointer::scalar_const_u64,
    ] {
        assert_eq!(query(&f, wide), None);
        assert_eq!(query(&f, x), None);
        assert_eq!(query(&f, y), Some(7));
    }
}

#[test]
fn complementary_comparisons_recognize_only_matching_scalar_wrappers() {
    use kfrc_body::{AggregateLayout, FieldLayout, SizeAlign};
    for (fields, width, float, variants) in [
        (1, 64, false, 0), (1, 64, false, 1), (1, 64, false, 2),
        (2, 32, false, 1), (1, 32, false, 1), (1, 64, true, 1),
    ] {
        let (mut f, bb, _, len) = pair(IntegerWidth::Pointer, IntegerWidth::Pointer);
        let field = if float {
            f.types.intern_shape(TypeShape::Float { bits: 64 })
        } else if width == 64 {
            f.ty(len)
        } else {
            int(&mut f.types, IntegerWidth::W32)
        };
        let size = fields * width / 8;
        let ty = f.types.intern(
            TypeShape::Adt { name: "wrapper".into() },
            Some(SizeAlign { size, align: width / 8 }),
        );
        let members: Vec<_> = (0..fields)
            .map(|i| FieldLayout { ty: field, offset: i * width / 8 }).collect();
        f.types.record_aggregate(ty, AggregateLayout {
            variants: vec![members.clone(); variants],
            fields: members,
        });
        let x = f.add_param(ty, ValueFact::Unknown, 0);
        let guard = bin(&mut f, bb, BinaryOp::Ge, x, len);
        for taken in [true, false] {
            let mut rel = BlockRelations::default();
            if taken {
                rel.ingest_true_cond(&f, guard);
            } else {
                rel.ingest_false_cond(&f, guard);
            }
            let q = SemanticQuery::with_block_rel(&f, &[], Some(&rel));
            let expected = (fields == 1 && width == 64 && !float && variants <= 1).then_some(!taken);
            assert_eq!(q.eval_cmp(BinaryOp::Lt, false, x, len, None), expected);
            assert_eq!(q.eval_cmp(BinaryOp::Gt, false, len, x, None), expected);
            assert_eq!(q.eval_cmp(BinaryOp::Lt, true, x, len, None), None);
            assert_eq!(q.max_u_of(x, None, 2), None);
        }
    }
}

#[test]
fn high_mask_bits_participate_in_comparisons_before_and_after_reduction() {
    for bit in [64, 100, 127] {
        let high = 1u128 << bit;
        let (mut f, bb, x, limit) = pair(IntegerWidth::W128, IntegerWidth::W128);
        let boolean = f.types.intern_shape(TypeShape::Bool);
        let id = f.add_const(ConstData::Scalar(high | 7));
        let mask = f.append_inst(
            bb, InstRec::new(Opcode::Const, AliasDomain::NONE, id.0, 0, 0),
            f.ty(x), ValueFact::Unknown,
        );
        let masked = bin(&mut f, bb, BinaryOp::BitAnd, x, mask);
        let ty = f.ty(limit);
        let eight = literal(&mut f, bb, ty, 8);
        let cmp = f.append_inst(
            bb, InstRec::binop(BinaryOp::Lt, false, masked.0, eight.0),
            boolean, ValueFact::Unknown,
        );
        f.return_ty = boolean;
        let after = reduced(f, bb, cmp);
        for n in [0, 7, high, high | 5, u128::MAX] {
            let args = [n, 42].map(EvalValue::Scalar128);
            assert_eq!(
                eval_function(&after, &args, &Default::default()).unwrap().value,
                EvalValue::Scalar(u64::from(n & high == 0))
            );
        }
    }
}

#[test]
fn equality_propagates_through_promoted_words_but_not_truncations() {
    for width in [IntegerWidth::Pointer, IntegerWidth::W32, IntegerWidth::W64] {
        let (mut f, bb, x, y) = pair(IntegerWidth::W64, IntegerWidth::W64);
        let t = int(&mut f.types, width);
        let one = literal(&mut f, bb, t, 1);
        let diff = f.append_inst(
            bb,
            InstRec::binop(BinaryOp::Sub, false, x.0, y.0),
            t,
            ValueFact::Unknown,
        );
        let guard = f.append_inst(
            bb,
            InstRec::binop(BinaryOp::Ne, false, y.0, x.0),
            t,
            ValueFact::Unknown,
        );
        let mut rel = BlockRelations::default();
        rel.ingest_true_cond(&f, guard);
        let q = SemanticQuery::with_block_rel(&f, &[], Some(&rel));
        // Truncating a non-zero difference can produce zero.
        let expected = (width != IntegerWidth::W32).then_some(false);
        assert_eq!(q.eval_cmp(BinaryOp::Lt, false, diff, one, None), expected);
        let mut rel = BlockRelations::default();
        rel.ingest_false_cond(&f, guard);
        let q = SemanticQuery::with_block_rel(&f, &[], Some(&rel));
        if width != IntegerWidth::W32 {
            assert_eq!(q.eval_cmp(BinaryOp::Lt, false, diff, one, None), Some(true));
        }
    }
}

#[test]
fn checked_region_reuses_the_increment_in_either_order() {
    for invert in [false, true] {
        let (mut f, entry, x, y) = pair(IntegerWidth::W8, IntegerWidth::W8);
        let [inside, outside] = [(); 2].map(|_| f.new_block());
        let t = f.ty(x);
        let one = literal(&mut f, entry, t, 1);
        let edge = |block| JumpTarget {
            block,
            args: Default::default(),
        };
        let (cmp, yes, no, first, last) = if invert {
            (
                BinaryOp::Ge,
                outside,
                inside,
                BinaryOp::Add,
                BinaryOp::AddUnchecked,
            )
        } else {
            (
                BinaryOp::Lt,
                inside,
                outside,
                BinaryOp::AddUnchecked,
                BinaryOp::Add,
            )
        };
        let cond = f.append_inst(
            entry,
            InstRec::binop(cmp, false, x.0, y.0),
            t,
            ValueFact::Unknown,
        );
        f.set_term(
            entry,
            Terminator::Branch {
                cond,
                then_target: edge(yes),
                else_target: edge(no),
            },
        );
        let [a, b] = [first, last].map(|op| {
            f.append_inst(
                inside,
                InstRec::binop(op, false, x.0, one.0),
                t,
                if op == BinaryOp::AddUnchecked {
                    ValueFact::UnsignedRange { min: 1, max: 255 }
                } else {
                    ValueFact::Unknown
                },
            )
        });
        let square = f.append_inst(
            inside,
            InstRec::binop(BinaryOp::Mul, false, a.0, b.0),
            t,
            ValueFact::Unknown,
        );
        f.set_term(inside, Terminator::Return(Some(square)));
        let wrap = f.append_inst(
            outside,
            InstRec::binop(BinaryOp::Add, false, x.0, one.0),
            t,
            ValueFact::Unknown,
        );
        f.set_term(outside, Terminator::Return(Some(wrap)));
        f.analyze_cfg_and_uses();
        let (after, _) = fused_forward_reduce(f.clone(), None, &NoCallees, false);
        assert!(after.insts().iter().any(|r| !r.is_dead()
            && r.op == Opcode::BinOp
            && decode_binop(r.aux) == BinaryOp::Mul
            && r.a == r.b));
        for g in [&f, &after] {
            verify_function(g).unwrap();
            for x in 0u64..=255 {
                for y in [0, 1, x, 255] {
                    let args = [x, y].map(EvalValue::Scalar);
                    let expected = if x < y { (x + 1) * (x + 1) } else { x + 1 };
                    assert_eq!(
                        eval_function(g, &args, &Default::default()).unwrap().value,
                        EvalValue::Scalar(expected & 255)
                    );
                }
            }
        }
    }
}

#[test]
fn a_result_range_does_not_prove_the_operands_fit() {
    for max in [248, 249] {
        let (mut f, bb, x, y) = pair(IntegerWidth::W8, IntegerWidth::W8);
        f.set_fact(x, ValueFact::UnsignedRange { min: 0, max });
        f.set_fact(y, ValueFact::UnsignedRange { min: 3, max: 7 });
        let a = bin(&mut f, bb, BinaryOp::AddUnchecked, x, y);
        f.set_fact(a, ValueFact::UnsignedRange { min: 3, max: 255 });
        let b = bin(&mut f, bb, BinaryOp::Add, y, x);
        let product = bin(&mut f, bb, BinaryOp::Mul, a, b);
        let after = reduced(f, bb, product);
        let mul = after.insts().iter().find(|r| !r.is_dead()
            && r.op == Opcode::BinOp && decode_binop(r.aux) == BinaryOp::Mul).unwrap();
        assert_eq!(mul.a == mul.b, max == 248);
        for x in 0..=max {
            for y in 3..=7 {
                if x + y <= 255 {
                    check(&after, x, y, (x + y).pow(2) & 255);
                }
            }
        }
    }
}

#[test]
fn strict_bounds_exclude_only_the_correct_endpoints() {
    for (op, inverted) in [(BinaryOp::Lt, false), (BinaryOp::Ge, true)] {
        let (mut f, entry, x, y) = pair(IntegerWidth::W8, IntegerWidth::W8);
        let [mid, safe, alt] = [(); 3].map(|_| f.new_block());
        let t = f.ty(x);
        let max = literal(&mut f, entry, t, 255);
        let edge = |block| JumpTarget {
            block,
            args: Default::default(),
        };
        let cond = f.append_inst(
            entry,
            InstRec::binop(op, false, x.0, y.0),
            t,
            ValueFact::Unknown,
        );
        let (yes, no) = if inverted { (alt, mid) } else { (mid, alt) };
        f.set_term(
            entry,
            Terminator::Branch {
                cond,
                then_target: edge(yes),
                else_target: edge(no),
            },
        );
        let test = f.append_inst(
            mid,
            InstRec::binop(BinaryOp::Eq, false, x.0, max.0),
            t,
            ValueFact::Unknown,
        );
        f.set_term(
            mid,
            Terminator::Branch {
                cond: test,
                then_target: edge(alt),
                else_target: edge(safe),
            },
        );
        f.set_term(alt, Terminator::Return(Some(y)));
        f.set_term(safe, Terminator::Return(Some(x)));
        f.analyze_cfg_and_uses();
        let table = DomRelationTable::build(&f, &DomTree::build(&f));
        let q = SemanticQuery::new(&f, &[], Some(&table));
        assert!(!q.may_equal_const(x, 255, Some(mid)));
        assert!(!q.may_equal_const(y, 0, Some(mid)));
        assert!(q.may_equal_const(x, 254, Some(mid)));
        assert!(q.may_equal_const(y, 1, Some(mid)));
        assert!(q.may_equal_const(x, 255, Some(alt)));
        assert!(q.may_equal_const(y, 0, Some(alt)));
        let (after, _) = fused_forward_reduce(f.clone(), None, &NoCallees, false);
        for g in [&f, &after] {
            verify_function(g).unwrap();
            for x in 0..=255 {
                for y in [0, 1, 127, 254, 255] {
                    let args = [x, y].map(EvalValue::Scalar);
                    assert_eq!(
                        eval_function(g, &args, &Default::default()).unwrap().value,
                        EvalValue::Scalar(x.min(y))
                    );
                }
            }
        }
    }
}

fn bin(f: &mut Function, bb: BlockId, op: BinaryOp, l: ValueId, r: ValueId) -> ValueId {
    f.append_inst(bb, InstRec::binop(op, false, l.0, r.0), f.ty(l), ValueFact::Unknown)
}

fn reduced(mut f: Function, bb: BlockId, result: ValueId) -> Function {
    f.set_term(bb, Terminator::Return(Some(result)));
    f.analyze_cfg_and_uses();
    verify_function(&f).unwrap();
    let (after, _) = fused_forward_reduce(f, None, &NoCallees, false);
    verify_function(&after).unwrap();
    after
}

fn check(f: &Function, x: u64, y: u64, expected: u64) {
    let args = [x, y].map(EvalValue::Scalar);
    assert_eq!(
        eval_function(f, &args, &Default::default()).unwrap().value,
        EvalValue::Scalar(expected),
        "x={x} y={y}"
    );
}

#[test]
fn mixed_integer_contracts_reuse_only_a_total_result() {
    use BinaryOp::*;
    for (plain, strong, result) in [
        (Add, AddUnchecked, 14),
        (Sub, SubUnchecked, 10),
        (Mul, MulUnchecked, 24),
        (Shl, ShlUnchecked, 48),
        (Shr, ShrUnchecked, 3),
        (BitOr, BitOrDisjoint, 14),
    ] {
        for (first, last) in [(plain, strong), (strong, plain), (strong, strong)] {
            let (mut f, bb, x, y) = pair(IntegerWidth::W64, IntegerWidth::W64);
            let a = bin(&mut f, bb, first, x, y);
            let b = if matches!(plain, Add | Mul | BitOr) {
                bin(&mut f, bb, last, y, x)
            } else {
                bin(&mut f, bb, last, x, y)
            };
            let sum = bin(&mut f, bb, Add, a, b);
            let after = reduced(f, bb, sum);
            let expected = if first == last { strong } else { plain };
            assert!(after.insts().iter().any(|r| !r.is_dead()
                && r.op == Opcode::BinOp && r.a == r.b && decode_binop(r.aux) == Add
                && decode_binop(after.inst(ValueId(r.a)).aux) == expected),
                "{first:?} then {last:?}");
            check(&after, 12, 2, 2 * result);
        }
    }
}

#[test]
fn gvn_preserves_shift_flags_pins_and_result_facts() {
    use kfrc_cfg_ir::ir::inst_flags;
    for flags in [inst_flags::SIGNED, inst_flags::PINNED, inst_flags::NONE] {
        let (mut f, bb, x, y) = pair(IntegerWidth::W64, IntegerWidth::W64);
        let a = bin(&mut f, bb, BinaryOp::ShrUnchecked, x, y);
        f.inst_mut(a).flags |= flags;
        if flags == inst_flags::NONE {
            f.set_fact(a, ValueFact::UnsignedRange { min: 0, max: 255 });
        }
        let b = bin(&mut f, bb, BinaryOp::Shr, x, y);
        let sum = bin(&mut f, bb, BinaryOp::Add, a, b);
        let after = reduced(f, bb, sum);
        for op in [BinaryOp::ShrUnchecked, BinaryOp::Shr] {
            assert!(after.insts().iter().any(|r| !r.is_dead()
                && r.op == Opcode::BinOp && decode_binop(r.aux) == op));
        }
        check(&after, 99, 3, 24);
    }
}

#[test]
fn shift_proofs_use_the_operand_width() {
    for (width, bits) in [
        (IntegerWidth::W8, 8u64),
        (IntegerWidth::W16, 16),
        (IntegerWidth::W32, 32),
    ] {
        let max = (1u64 << bits) - 1;
        for count in [bits - 1, bits, bits + 1, bits * 2 + 1, 255] {
            let (mut f, bb, x, y) = pair(width, width);
            let ty = f.ty(x);
            let k = literal(&mut f, bb, ty, count);
            let one = literal(&mut f, bb, ty, 1);
            let shr = bin(&mut f, bb, BinaryOp::Shr, x, k);
            let cmp = bin(&mut f, bb, BinaryOp::Lt, shr, one);
            let q = SemanticQuery::new(&f, &[], None);
            assert_eq!(q.max_u_of(shr, None, 3), Some(max >> (count % bits)));
            let after = reduced(f.clone(), bb, cmp);
            let shl = bin(&mut f, bb, BinaryOp::Shl, x, k);
            let or = bin(&mut f, bb, BinaryOp::BitOr, shl, y);
            let mask = literal(&mut f, bb, ty, 7);
            let low = bin(&mut f, bb, BinaryOp::BitAnd, or, mask);
            f.set_term(bb, Terminator::Return(Some(low)));
            f.analyze_cfg_and_uses();
            crate::idioms::run_demanded_bits(&mut f);
            verify_function(&f).unwrap();
            for a in [0, 1, 2, 127, 128, max] {
                check(&after, a, 0, u64::from((a >> (count % bits)) < 1));
                check(&f, a, 4, ((a << (count % bits)) | 4) & 7);
            }
        }
    }
}

#[test]
fn removing_the_shift_mask_must_not_introduce_an_unchecked_count() {
    for op in [BinaryOp::ShlUnchecked, BinaryOp::ShrUnchecked] {
        let (mut f, bb, x, y) = pair(IntegerWidth::W8, IntegerWidth::W32);
        let ty = f.ty(y);
        let mask = literal(&mut f, bb, ty, 7);
        let count = bin(&mut f, bb, BinaryOp::BitAnd, y, mask);
        let result = bin(&mut f, bb, op, x, count);
        let after = reduced(f, bb, result);
        assert!(!after.insts().iter().any(|r| !r.is_dead()
            && r.op == Opcode::BinOp && decode_binop(r.aux) == op));
        for k in [0, 1, 7, 8, 9, 17, u32::MAX] {
            let expected = if op == BinaryOp::ShlUnchecked {
                129u8.wrapping_shl(k)
            } else {
                129u8.wrapping_shr(k)
            };
            check(&after, 129, k.into(), expected.into());
        }
    }
}

#[test]
fn wrapping_shift_chains_survive_truncation() {
    use kfrc_cfg_ir::ir::encode_cast;
    for count in [15, 16, 17, 33, u64::MAX] {
        let (mut f, bb, x, y) = pair(IntegerWidth::W8, IntegerWidth::W8);
        let byte = f.ty(x);
        let word = int(&mut f.types, IntegerWidth::W16);
        let wide = int(&mut f.types, IntegerWidth::W64);
        let cast = |f: &mut Function, v: ValueId, ty| {
            let rec = InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), v.0, 0);
            f.append_inst(bb, rec, ty, ValueFact::Unknown)
        };
        let a = cast(&mut f, x, word);
        let b = cast(&mut f, y, word);
        let k = literal(&mut f, bb, wide, count);
        let one = literal(&mut f, bb, word, 1);
        let shifted = bin(&mut f, bb, BinaryOp::Shl, b, k);
        let merged = bin(&mut f, bb, BinaryOp::BitOr, a, shifted);
        let low = cast(&mut f, merged, byte);
        let merged = reduced(f.clone(), bb, low);
        let doubled = bin(&mut f, bb, BinaryOp::Shl, b, one);
        let back = bin(&mut f, bb, BinaryOp::Shr, doubled, k);
        let low = cast(&mut f, back, byte);
        let chain = reduced(f, bb, low);
        for y in [1u16, 3, 128, 255] {
            check(&merged, 4, y.into(), (4 | y.wrapping_shl(count as u32) as u8).into());
            check(&chain, 4, y.into(), ((y * 2).wrapping_shr(count as u32) as u8).into());
        }
    }
}
