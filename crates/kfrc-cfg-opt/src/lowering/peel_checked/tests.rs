use super::*;
use crate::reducers::emit_scalar_const;
use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign};
use kfrc_cfg_ir::{
    alias::AliasDomain,
    eval::{EvalValue, Memory, eval_function_with_memory},
    ir::{InstRec, encode_binop, encode_cast, inst_flags},
    verify::verify_function,
};

// Return the parsed prefix or distinguish the three error paths.
fn fixture(factor: u64) -> Function {
    let mut types = RecordedTypes::new();
    let w = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let u = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let bit = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let pair = types.intern(
        TypeShape::Tuple(vec![w, bit]),
        Some(SizeAlign { size: 16, align: 8 }),
    );
    let mut f = Function::new(
        "accumulate",
        FunctionAbi {
            args: vec![PassMode::Direct; 2],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        w,
        types,
    );
    let [base, len] = [(); 2].map(|_| f.add_param(w, ValueFact::Unknown, 0));
    let [
        entry,
        h,
        read,
        guard,
        check,
        mul,
        add,
        latch,
        leave,
        empty,
        positive,
        leading,
        overflow,
        ok,
        err,
    ] = std::array::from_fn(|_| f.new_block());
    let [z, one, scale, bad, lead, over] =
        [0, 1, factor, 101, 102, 103].map(|n| emit_scalar_const(&mut f, entry, n, w));
    let [offset, max] = [48, 9].map(|n| emit_scalar_const(&mut f, entry, n, u));
    let [i, acc] = [(); 2].map(|_| f.add_block_param(h, w));
    let branch = |cond, t, e| Terminator::Branch {
        cond,
        then_target: plain_target(t),
        else_target: plain_target(e),
    };
    let args = f.push_edge_args(&[z, z]);
    f.set_term(entry, Terminator::Goto(JumpTarget { block: h, args }));

    let op = |f: &mut Function, b, code, x: ValueId, y: ValueId, ty| {
        f.append_inst(
            b,
            InstRec::binop(code, false, x.0, y.0),
            ty,
            ValueFact::Unknown,
        )
    };
    let put = |f: &mut Function, b, opcode, aux, x: ValueId, y: ValueId, ty| {
        f.append_inst(
            b,
            InstRec::new(opcode, AliasDomain::NONE, aux, x.0, y.0),
            ty,
            ValueFact::Unknown,
        )
    };
    let cond = op(&mut f, h, BinaryOp::Lt, i, len, bit);
    f.set_term(h, branch(cond, read, leave));
    let ptr = put(&mut f, read, Opcode::IndexAddr, 1, base, i, w);
    let x = put(&mut f, read, Opcode::Load, 0, ptr, ValueId(0), u);
    f.inst_mut(x).alias = AliasDomain::SHARED_UNKNOWN;
    let d = op(&mut f, read, BinaryOp::Sub, x, offset, u);
    let test = op(&mut f, read, BinaryOp::Le, d, max, bit);
    f.set_term(read, branch(test, guard, leave));
    let a = op(&mut f, guard, BinaryOp::Eq, acc, z, bit);
    f.set_term(guard, branch(a, check, mul));
    let nonzero = op(&mut f, check, BinaryOp::Gt, i, z, bit);
    f.set_term(check, branch(nonzero, leading, mul));
    let m = put(
        &mut f,
        mul,
        Opcode::CheckedBinOp,
        encode_binop(BinaryOp::MulWithOverflow),
        acc,
        scale,
        pair,
    );
    let lo = put(&mut f, mul, Opcode::ExtractWord, 0, m, ValueId(0), w);
    let of1 = put(&mut f, mul, Opcode::ExtractWord, 1, m, ValueId(0), bit);
    f.set_term(mul, branch(of1, overflow, add));
    let item = put(
        &mut f,
        add,
        Opcode::Cast,
        encode_cast(CastKind::IntToInt),
        d,
        ValueId(0),
        w,
    );
    let checked = put(
        &mut f,
        add,
        Opcode::CheckedBinOp,
        encode_binop(BinaryOp::AddWithOverflow),
        lo,
        item,
        pair,
    );
    let of2 = put(
        &mut f,
        add,
        Opcode::ExtractWord,
        1,
        checked,
        ValueId(0),
        bit,
    );
    f.set_term(add, branch(of2, overflow, latch));
    let sum = op(&mut f, latch, BinaryOp::AddUnchecked, lo, item, w);
    let step = op(&mut f, latch, BinaryOp::Add, i, one, w);
    let args = f.push_edge_args(&[step, sum]);
    f.set_term(latch, Terminator::Goto(JumpTarget { block: h, args }));
    let valid = op(&mut f, leave, BinaryOp::Gt, i, z, bit);
    f.set_term(leave, branch(valid, positive, empty));
    f.set_term(empty, branch(i, leading, err));
    f.set_term(positive, branch(i, ok, overflow));
    let invalid = op(&mut f, err, BinaryOp::Add, bad, i, w);
    let invalid = op(&mut f, err, BinaryOp::Add, invalid, acc, w);
    for (bb, v) in [(ok, acc), (err, invalid), (leading, lead), (overflow, over)] {
        f.set_term(bb, Terminator::Return(Some(v)));
    }
    f.analyze_cfg_and_uses();
    f
}

fn run(f: &Function, input: &[u8]) -> (EvalValue, u64) {
    let mut mem = Memory::new();
    let ptr = if input.is_empty() {
        u64::MAX
    } else {
        mem.alloc(input.len(), 1)
    };
    if !input.is_empty() {
        mem.write_bytes(ptr, input).unwrap();
    }
    let args = [ptr, input.len() as u64].map(EvalValue::Scalar);
    let r = eval_function_with_memory(f, &args, &Default::default(), &mut mem).unwrap();
    (r.value, r.stats.loads_executed)
}

#[test]
fn same_reads_and_checked_results() {
    for factor in [0, 1, 7, 10, u64::MAX] {
        let before = fixture(factor);
        let mut after = before.clone();
        assert!(fold(&mut after));
        super::super::post_lir::lir_cleanup(&mut after);
        crate::forward::cleanup_layout_cfg(&mut after);
        after.analyze_cfg_and_uses();
        verify_function(&before).unwrap();
        verify_function(&after).unwrap();
        let compare =
            |s: &[u8]| assert_eq!(run(&after, s), run(&before, s), "{s:?}, factor={factor}");
        for s in [
            &b""[..],
            b"0",
            b"1234",
            b"012",
            b"1_0",
            b"88888888888888888888888",
            b"18446744073709551615",
            b"18446744073709551616",
            b"18446744073709551620",
        ] {
            compare(s);
        }
        for x in 0..=u8::MAX {
            compare(&[x]);
            compare(&[x, b'7']);
            compare(&[b'0', x]);
            compare(&[b'2', x, b'3']);
        }
        if factor == 10 {
            for (s, n) in [
                (&b""[..], 101),
                (b"00", 102),
                (b"9,", 9),
                (b"18446744073709551615", u64::MAX),
                (b"18446744073709551616", 103),
                (b"18446744073709551620", 103),
            ] {
                assert_eq!(run(&after, s).0, EvalValue::Scalar(n));
            }
        }
    }
}

#[test]
fn no_peeling_with_alternate_entries_live_tests_or_unsafe_arithmetic() {
    for mode in 0..12 {
        let mut f = fixture(10);
        let one = f.blocks[0].insts[1];
        let h = f.blocks[1].insts[0];
        let i = f.blocks[1].params[0];
        let ptr = f.blocks[2].insts[0];
        let load = f.blocks[2].insts[1];
        let m = f.blocks[5].insts[0];
        let add = f.blocks[6].insts[1];
        let step = f.blocks[7].insts[1];
        match mode {
            0 => f.inst_mut(ptr).aux = 2,
            1 => f.inst_mut(load).flags |= inst_flags::PINNED,
            2 => f.inst_mut(load).aux = 1,
            3 => f.inst_mut(h).flags |= inst_flags::SIGNED,
            4 => f.inst_mut(m).flags |= inst_flags::SIGNED,
            5 => f.inst_mut(add).aux = encode_binop(BinaryOp::SubWithOverflow),
            6 => f.inst_mut(step).b = i.0,
            7 => f.blocks[4].is_feature_guard = true,
            8 => f.set_term(BlockId(11), Terminator::Goto(plain_target(BlockId(2)))),
            9 => f.set_term(BlockId(11), Terminator::Goto(plain_target(BlockId(14)))),
            10 => {
                f.append_inst(
                    BlockId(9),
                    InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, h.0, 0),
                    f.ty(h),
                    ValueFact::Unknown,
                );
            }
            _ => f.edge_args[1] = one,
        }
        assert!(!fold(&mut f), "case {mode}");
    }
}
