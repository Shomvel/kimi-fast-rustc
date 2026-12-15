use kfrc_body::{
    FunctionAbi, IntegerWidth, Mutability, PassMode, RecordedTypes, SizeAlign, TypeShape,
};
use kfrc_cfg_ir::{
    LirFunction,
    alias::AliasDomain,
    ir::{ConstData, Function, InstRec, Opcode, StackSlotDecl, Terminator, ValueFact, inst_flags},
};
use kfrc_cfg_x64::{eval::eval_machine, lower_to_x86_64, mir::MInst};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Kind {
    Copy,
    PinnedLoad,
    InterveningWrite,
    Reused,
}

fn check(kind: Kind, from: u32, to: u32, lane: u32) {
    let mut types = RecordedTypes::new();
    let int = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let buf = types.intern(
        TypeShape::Array {
            element: int,
            length: 4,
        },
        Some(SizeAlign { size: 32, align: 8 }),
    );
    let ptr = types.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Mut,
            pointee: int,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let unit = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let mut f = Function::new(
        "overlap",
        FunctionAbi {
            args: vec![PassMode::Direct; 2],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        int,
        types,
    );
    let pair = f.intern_simd_ty(int, 2);
    let [a, b] = std::array::from_fn(|_| f.add_param(int, ValueFact::Unknown, 0));
    let bb = f.new_block();
    let [src, mirror] = [0, 1].map(|i| {
        let alias = AliasDomain::local(i);
        let slot = f.add_slot(StackSlotDecl {
            ty: buf,
            size: 32,
            align: 8,
            alias,
            is_indirect_ret: false,
        });
        f.append_inst(
            bb,
            InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
            ptr,
            ValueFact::NonNull,
        )
    });
    let local = AliasDomain::local(0);
    for (off, val) in [(from, a), (from + 8, b)] {
        f.append_inst(
            bb,
            InstRec::new(Opcode::Store, local, off, src.0, val.0),
            unit,
            ValueFact::Unknown,
        );
    }
    let mut r = InstRec::new(Opcode::Load, local, from, src.0, 0);
    if kind == Kind::PinnedLoad {
        r.flags |= inst_flags::PINNED;
    }
    let tmp = f.append_inst(bb, r, pair, ValueFact::Unknown);
    let w = InstRec::new(Opcode::Store, local, to, src.0, tmp.0);
    assert!(w.is_pinned());
    if kind == Kind::InterveningWrite {
        // Loading after this store would return b for the low lane.
        f.append_inst(
            bb,
            InstRec::new(Opcode::Store, local, from, src.0, b.0),
            unit,
            ValueFact::Unknown,
        );
    }
    f.append_inst(bb, w, unit, ValueFact::Unknown);
    if kind == Kind::Reused {
        f.append_inst(bb, w, unit, ValueFact::Unknown);
    }
    // Copy the destination into a distinct local as in an ABI copy-out.
    let n = f.add_const(ConstData::Scalar(16));
    let len = f.append_inst(
        bb,
        InstRec::new(Opcode::Const, AliasDomain::NONE, n.0, 0, 0),
        int,
        ValueFact::Const(16),
    );
    let addr = f.append_inst(
        bb,
        InstRec::new(Opcode::FieldAddr, local, to, src.0, 0),
        ptr,
        ValueFact::NonNull,
    );
    let (start, count) = f.push_extra(&[mirror.0, addr.0, len.0]);
    f.append_inst(
        bb,
        InstRec::new(Opcode::CopyBytes, AliasDomain::local(1), 1, start, count),
        unit,
        ValueFact::Unknown,
    );
    let result = f.append_inst(
        bb,
        InstRec::new(Opcode::Load, AliasDomain::local(1), lane * 8, mirror.0, 0),
        int,
        ValueFact::Unknown,
    );
    f.set_term(bb, Terminator::Return(Some(result)));
    f.recompute_uses();
    let lir = LirFunction::try_seal(f).unwrap();
    let m = lower_to_x86_64(&lir).mfunc;
    let packs = m
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .any(|i| matches!(i, MInst::MovHiToXmm { .. }));
    assert_eq!(packs, kind != Kind::Copy, "{kind:?}");
    for args in [
        [1, 2],
        [u64::MAX, 0],
        [0xaabbccddeeff1122, 0x337799bbee004411],
    ] {
        assert_eq!(
            eval_machine(&m, &args).unwrap().0,
            args[lane as usize],
            "{kind:?} {from} -> {to}"
        );
    }
}

#[test]
fn split_both_reads_before_either_store() {
    for kind in [
        Kind::Copy,
        Kind::PinnedLoad,
        Kind::InterveningWrite,
        Kind::Reused,
    ] {
        for (from, to) in [(0, 8), (8, 0), (8, 8), (0, 16)] {
            for lane in 0..2 {
                check(kind, from, to, lane)
            }
        }
    }
}
