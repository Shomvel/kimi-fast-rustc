use super::*;
use crate::lowering::post_lir::lir_cleanup;
use crate::reducers::{emit_scalar_const, plain_target};
use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign, TypeShape};
use kfrc_cfg_ir::eval::{EvalValue, eval_function};
use kfrc_cfg_ir::ir::{StackSlotDecl, inst_flags};
use kfrc_cfg_ir::verify::verify_function;

#[test]
fn initialized_pair_word_or_default() {
    let mut types = RecordedTypes::new();
    let w = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let pair = types.intern(
        TypeShape::Tuple(vec![w, w]),
        Some(SizeAlign { size: 16, align: 8 }),
    );
    let unit = types.intern_shape(TypeShape::Unit);
    let mut f = Function::new(
        "interval",
        FunctionAbi {
            args: vec![PassMode::Direct; 3],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        w,
        types,
    );
    let [x, y, z] = [(); 3].map(|_| f.add_param(w, ValueFact::Unknown, 0));
    let [entry, some, none, join] = std::array::from_fn(|_| f.new_block());
    let local = AliasDomain::local(0);
    let slot = f.add_slot(StackSlotDecl {
        ty: w,
        size: 24,
        align: 8,
        alias: local,
        is_indirect_ret: false,
    });
    let zero = emit_scalar_const(&mut f, entry, 0, w);
    let one = emit_scalar_const(&mut f, entry, 1, w);
    let mut push = |b, op, aux, a, d, ty| {
        let domain = match op {
            Opcode::PackWords | Opcode::Select => AliasDomain::NONE,
            _ => local,
        };
        f.append_inst(
            b,
            InstRec::new(op, domain, aux, a, d),
            ty,
            ValueFact::Unknown,
        )
    };
    let base = push(entry, Opcode::SlotAddr, slot.0, 0, 0, w);
    let packed = push(some, Opcode::PackWords, 0, x.0, y.0, pair);
    let addr = push(some, Opcode::FieldAddr, 8, base.0, 0, w);
    push(some, Opcode::Store, 0, addr.0, packed.0, unit);
    let mark = push(some, Opcode::Store, 0, base.0, one.0, unit);
    push(none, Opcode::Store, 0, base.0, zero.0, unit);
    let tag = push(join, Opcode::Load, 0, base.0, 0, w);
    let at = push(join, Opcode::FieldAddr, 8, base.0, 0, w);
    let value = push(join, Opcode::Load, 0, at.0, 0, w);
    let selected = push(join, Opcode::Select, tag.0, value.0, z.0, w);
    f.set_term(
        entry,
        Terminator::Branch {
            cond: x,
            then_target: plain_target(some),
            else_target: plain_target(none),
        },
    );
    for b in [some, none] {
        f.set_term(b, Terminator::Goto(plain_target(join)));
    }
    f.set_term(join, Terminator::Return(Some(selected)));
    f.analyze_cfg_and_uses();
    let before = f.clone();
    assert!(fold(&mut f));
    lir_cleanup(&mut f);
    verify_function(&f).unwrap();
    assert!(f.inst(value).is_dead());
    assert!(f.inst(mark).is_dead());

    // A surviving observer still requires the stores, even after the
    // selected value itself no longer depends on the slot.
    let mut observed = before.clone();
    let observe = observed.append_inst(
        join,
        InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, base.0, 0),
        w,
        ValueFact::Unknown,
    );
    observed.inst_mut(observe).flags |= inst_flags::PINNED;
    observed.analyze_cfg_and_uses();
    assert!(fold(&mut observed));
    lir_cleanup(&mut observed);
    verify_function(&observed).unwrap();
    assert!(observed.inst(value).is_dead());
    assert!(!observed.inst(mark).is_dead());
    for x in [0, 1, u64::MAX] {
        let args = [x, 72, 48].map(EvalValue::Scalar);
        for func in [&before, &f] {
            assert_eq!(
                eval_function(func, &args, &Default::default())
                    .unwrap()
                    .value,
                EvalValue::Scalar(if x == 0 { 48 } else { x })
            );
        }
    }
    for mode in 0..6 {
        let mut bad = before.clone();
        match mode {
            0 => bad.inst_mut(mark).b = x.0,
            1 => bad.inst_mut(addr).aux = 4,
            2 => bad.inst_mut(value).flags |= inst_flags::PINNED,
            3 => {
                bad.append_inst(
                    some,
                    InstRec::new(Opcode::Store, local, 8, base.0, y.0),
                    unit,
                    ValueFact::Unknown,
                );
            }
            4 => bad.inst_mut(packed).aux = 1,
            _ => {
                bad.append_inst(
                    join,
                    InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, value.0, 0),
                    w,
                    ValueFact::Unknown,
                );
            }
        }
        bad.analyze_cfg_and_uses();
        assert!(!fold(&mut bad));
    }
}
