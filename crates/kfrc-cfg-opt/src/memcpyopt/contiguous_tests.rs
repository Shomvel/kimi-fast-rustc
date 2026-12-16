use super::inplace_nrvo::run_narrow_and_inplace_copies;
use super::*;
use kfrc_body::{FunctionAbi, PassMode, RecordedTypes, TyId};
use kfrc_cfg_ir::eval::{EvalValue, Memory, eval_function_with_memory};
use kfrc_cfg_ir::ir::StackSlotDecl;
use kfrc_cfg_ir::verify::verify_function;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Shape {
    Dense,
    Observed,
    HoleAndOverlap,
}

const GUARD: u64 = 0x7265_414c_6242_594c;
const FIELDS: [(u32, u32); 10] = [
    (0, 8),
    (8, 8),
    (16, 8),
    (24, 8),
    (32, 8),
    (40, 8),
    (48, 1),
    (49, 4),
    (53, 2),
    (55, 1),
];

fn packet(shape: Shape) -> Function {
    let mut tys = RecordedTypes::new();
    let mut int = |width, bytes| {
        tys.intern(
            TypeShape::Int {
                width,
                signed: false,
            },
            Some(SizeAlign {
                size: bytes,
                align: bytes,
            }),
        )
    };
    let u8 = int(IntegerWidth::W8, 1);
    let u16 = int(IntegerWidth::W16, 2);
    let u32 = int(IntegerWidth::W32, 4);
    let word = int(IntegerWidth::W64, 8);
    let unit = tys.intern_shape(TypeShape::Unit);
    let mut record = |name: &str, size| {
        let rec = tys.intern(
            TypeShape::Adt { name: name.into() },
            Some(SizeAlign { size, align: 8 }),
        );
        let ptr = tys.intern(
            TypeShape::PlaceAddress { pointee: rec },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        (rec, ptr)
    };
    let small = record("Record", 56);
    let large = record("WithTrailer", 72);
    let mut f = Function::new(
        "construct",
        FunctionAbi {
            args: vec![PassMode::Direct; 2],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        word,
        tys,
    );
    let bb = f.new_block();
    let result = f.add_param(large.1, ValueFact::NonNull, 72);
    let seed = f.add_param(word, ValueFact::Unknown, 0);
    let append = |f: &mut Function, rec, ty: TyId| f.append_inst(bb, rec, ty, ValueFact::Unknown);
    let mut slot = |index, (ty, ptr), size| {
        let alias = AliasDomain::local(index);
        let id = f.add_slot(StackSlotDecl {
            ty,
            size,
            align: 8,
            alias,
            is_indirect_ret: false,
        });
        append(
            &mut f,
            InstRec::new(Opcode::SlotAddr, alias, id.0, 0, 0),
            ptr,
        )
    };
    let src = slot(0, small, 56);
    let dst = slot(1, large, 72);
    let lit = |f: &mut Function, x: u64, ty| {
        let constant = f.add_const(ConstData::Scalar(x.into()));
        f.append_inst(
            bb,
            InstRec::new(Opcode::Const, AliasDomain::NONE, constant.0, 0, 0),
            ty,
            ValueFact::Const(x),
        )
    };
    // These are laid out just like ten mixed-width fields in a packed 56-byte value.
    let values = [
        lit(&mut f, 0xac, u8),
        lit(&mut f, 0x793f5c2e, u32),
        lit(&mut f, 0xd327, u16),
        lit(&mut f, 0x8b, u8),
    ];
    let n = lit(&mut f, 56, word);
    let full = lit(&mut f, 72, word);
    let guard = lit(&mut f, GUARD, word);
    let store = |f: &mut Function, index, offset, addr: ValueId, value: ValueId| {
        append(
            f,
            InstRec::new(
                Opcode::Store,
                AliasDomain::local(index),
                offset,
                addr.0,
                value.0,
            ),
            unit,
        );
    };
    for off in [0, 56, 64] {
        store(&mut f, 1, off, dst, guard);
    }
    for (i, (mut off, _)) in FIELDS.into_iter().enumerate() {
        let value = if i >= 6 {
            values[i - 6]
        } else if i == 4 && shape == Shape::Observed {
            // Moving earlier stores into dst prematurely would change this read.
            append(
                &mut f,
                InstRec::new(Opcode::Load, AliasDomain::local(1), 0, dst.0, 0),
                word,
            )
        } else {
            seed
        };
        if shape == Shape::HoleAndOverlap && i == 8 {
            off = 52;
        } // repeated byte 52, undefined byte 54
        store(&mut f, 0, off, src, value);
    }
    for (to, from, len, alias) in [
        (dst, src, n, AliasDomain::local(1)),
        (result, dst, full, AliasDomain::SHARED_UNKNOWN),
    ] {
        let (a, b) = f.push_extra(&[to.0, from.0, len.0]);
        append(
            &mut f,
            InstRec::new(Opcode::CopyBytes, alias, 1, a, b),
            unit,
        );
    }
    f.set_term(bb, Terminator::Return(Some(seed)));
    f
}

fn evaluate(f: &Function, seed: u64) -> Vec<u8> {
    let mut mem = Memory::new();
    let out = mem.alloc(72, 8);
    let args = [EvalValue::Scalar(out), EvalValue::Scalar(seed)];
    let run = eval_function_with_memory(f, &args, &HashMap::default(), &mut mem).unwrap();
    assert_eq!(run.value, EvalValue::Scalar(seed));
    mem.read_bytes(out, 72).unwrap().to_vec()
}

fn check(shape: Shape) {
    let before = packet(shape);
    let mut after = before.clone();
    run_narrow_and_inplace_copies(
        &mut after,
        &mut MemcpyOptStats::default(),
        &before.compute_rpo(),
    );
    verify_function(&before).unwrap();
    verify_function(&after).unwrap();
    for seed in [0, 0xdcee_b9a8_8070_4562, u64::MAX] {
        let mut bytes = Vec::new();
        for word in 0..6 {
            let val = if shape == Shape::Observed && word == 4 {
                GUARD
            } else {
                seed
            };
            bytes.extend_from_slice(&val.to_le_bytes());
        }
        bytes.extend_from_slice(&[0xac, 0x2e, 0x5c, 0x3f, 0x79, 0x27, 0xd3, 0x8b]);
        bytes.extend_from_slice(&GUARD.to_le_bytes());
        bytes.extend_from_slice(&GUARD.to_le_bytes());
        if shape == Shape::HoleAndOverlap {
            bytes[52..54].copy_from_slice(&[0x27, 0xd3]);
        }
        for f in [&before, &after] {
            let actual = evaluate(f, seed);
            for (i, (a, b)) in actual.iter().zip(&bytes).enumerate() {
                if shape == Shape::HoleAndOverlap && i == 54 {
                    continue;
                } // No value contract for this byte.
                assert_eq!(a, b, "{shape:?} byte {i}, seed {seed}");
            }
        }
    }
    // The only block runs exactly once. The second copy publishes the whole
    // 72-byte outer object; the first is the 56-byte temporary under test.
    let executed = |f: &Function| {
        f.blocks[0]
            .insts
            .iter()
            .map(|&v| f.inst(v))
            .filter(|r| !r.is_dead() && r.op == Opcode::CopyBytes)
            .count()
    };
    assert_eq!(executed(&before), 2);
    assert_eq!(
        executed(&after),
        if shape == Shape::Dense { 1 } else { 2 },
        "{shape:?}"
    );
}

#[test]
fn dense_construction_preserves_payload_and_destination_trailer() {
    check(Shape::Dense);
}

#[test]
fn interrupted_and_overlapping_store_sequences_keep_the_snapshot() {
    check(Shape::Observed);
    check(Shape::HoleAndOverlap);
}

/// Regression for an inlined aggregate constructor. The predecessor owning
/// the slot can be numbered *after* all its projected writes. It still
/// dominates them. The direct prefix alone must never replace the copy.
#[test]
fn a_late_numbered_definition_preserves_every_projected_field() {
    use kfrc_cfg_ir::ir::JumpTarget;
    for depth in [1, 3, 12] {
        let mut f = packet(Shape::Dense);
        let entry = BlockId(0);
        let body = f.new_block();
        let mut base = f.blocks[0].insts[0];
        let next = |block| {
            Terminator::Goto(JumpTarget {
                block,
                args: Default::default(),
            })
        };
        let tail = f.blocks[0].insts.split_off(2);
        let mut prev = (0..depth).map(|_| f.new_block()).collect::<Vec<_>>();
        let root = prev.pop().unwrap();
        f.blocks[root.index()].insts = std::mem::take(&mut f.blocks[0].insts);
        f.set_term(entry, next(root));
        let mut block = root;
        for to in prev.into_iter().rev() {
            f.set_term(block, next(to));
            block = to;
            base = f.append_inst(
                block,
                InstRec::new(Opcode::Copy, AliasDomain::local(0), 0, base.0, 0),
                f.ty(base),
                ValueFact::NonNull,
            );
        }
        f.set_term(block, next(body));
        let field = f.append_inst(
            body,
            InstRec::new(Opcode::FieldAddr, AliasDomain::local(0), 48, base.0, 0),
            f.ty(base),
            ValueFact::NonNull,
        );
        for &v in &tail {
            let r = f.inst_mut(v);
            if r.op == Opcode::Store && r.alias == AliasDomain::local(0) && r.aux >= 48 {
                r.a = field.0;
                r.aux -= 48;
            }
        }
        f.blocks[body.index()].insts.extend(tail);
        f.set_term(body, Terminator::Return(Some(f.param_values[1])));
        f.recompute_uses();
        verify_function(&f).unwrap();
        let before = f.clone();
        let rpo = f.compute_rpo();
        run_narrow_and_inplace_copies(&mut f, &mut MemcpyOptStats::default(), &rpo);
        verify_function(&f).unwrap();
        for n in [0, 0x1122334455667788, u64::MAX] {
            let want = evaluate(&before, n);
            assert_eq!(
                &want[48..56],
                &[0xac, 0x2e, 0x5c, 0x3f, 0x79, 0x27, 0xd3, 0x8b]
            );
            assert_eq!(evaluate(&f, n), want, "depth {depth}");
        }
    }
}
