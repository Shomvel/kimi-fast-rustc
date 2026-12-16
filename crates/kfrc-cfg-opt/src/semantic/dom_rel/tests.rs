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
                ValueFact::Unknown,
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
