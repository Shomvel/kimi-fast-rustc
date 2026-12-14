use kfrc_body::{
    CastKind, FunctionAbi, IntegerWidth, Mutability, PassMode, RecordedTypes, SizeAlign, TyId,
    TypeShape,
};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::eval::{EvalValue, Memory, eval_function_with_memory};
use kfrc_cfg_ir::ir::{
    ConstData, Function, InstRec, Opcode, SlotId, StackSlotDecl, Terminator, ValueFact, ValueId,
    encode_cast,
};
use kfrc_cfg_ir::verify::verify_function;
use kfrc_cfg_opt::forward::{ForwardStats, promote_local_slots};

#[derive(Clone, Copy, PartialEq, Debug)]
enum Case {
    Swap,
    Uncertified,
    NonInteger,
    MissingSave,
    PartialSave,
    ExtraRead,
    Captured,
    LifetimeEnd,
}

fn fixture(size: u32, case: Case) -> (Function, TyId) {
    let mut types = RecordedTypes::new();
    let layout = |n: u32| Some(SizeAlign { size: n.into(), align: n.into() });
    let width = match size {
        1 => IntegerWidth::W8,
        2 => IntegerWidth::W16,
        4 => IntegerWidth::W32,
        8 => IntegerWidth::W64,
        _ => unreachable!(),
    };
    let word = types.intern(TypeShape::Int { width, signed: false }, layout(size));
    let unit = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let count = types.intern(
        TypeShape::Int { width: IntegerWidth::W64, signed: false },
        layout(8),
    );
    let wrapped = types.intern(TypeShape::Adt { name: "MaybeUninit".into() }, layout(size));
    if case != Case::Uncertified {
        let inner = if case == Case::NonInteger {
            types.intern(TypeShape::Float { bits: 64 }, layout(8))
        } else {
            word
        };
        types.record_maybe_uninit(wrapped, inner);
    }
    let addr = types.intern(TypeShape::PlaceAddress { pointee: wrapped }, layout(8));
    let ptr = types.intern(
        TypeShape::RawPointer { mutability: Mutability::Mut, pointee: word },
        layout(8),
    );
    let mut f = Function::new(
        "raw_swap",
        FunctionAbi { args: vec![PassMode::Direct; 2], ret: PassMode::Ignore, c_variadic: false },
        unit,
        types,
    );
    let a = f.add_param(ptr, ValueFact::Unknown, 0);
    let b = f.add_param(ptr, ValueFact::Unknown, 0);
    let bb = f.new_block();
    let local = AliasDomain::local(0);
    let shared = AliasDomain::SHARED_UNKNOWN;
    let slot = f.add_slot(StackSlotDecl {
        ty: wrapped, size, align: size, alias: local, is_indirect_ret: false,
    });
    let one = f.add_const(ConstData::Scalar(1));
    let n = f.append_inst(
        bb, InstRec::new(Opcode::Const, AliasDomain::NONE, one.0, 0, 0), count, ValueFact::Const(1),
    );
    let emit = |f: &mut Function, op, alias, aux, x, y, ty| {
        f.append_inst(bb, InstRec::new(op, alias, aux, x, y), ty, ValueFact::Unknown)
    };
    emit(&mut f, Opcode::StorageLive, local, slot.0, 0, 0, unit);
    let tmp = emit(&mut f, Opcode::SlotAddr, local, slot.0, 0, 0, addr);
    let cast = |f: &mut Function| {
        emit(f, Opcode::Escape, local, 0, tmp.0, 0, unit);
        emit(f, Opcode::Cast, local, encode_cast(CastKind::PtrToPtr), tmp.0, 0, ptr)
    };
    let copy = |f: &mut Function, dst: ValueId, src: ValueId, bytes| {
        let (start, len) = f.push_extra(&[dst.0, src.0, n.0]);
        emit(f, Opcode::CopyBytes, shared, bytes, start, len, unit)
    };
    let input = cast(&mut f);
    if case != Case::MissingSave {
        copy(&mut f, input, a, if case == Case::PartialSave { size / 2 } else { size });
    }
    // Overwrite the source before restoring the snapshot, as in ptr::swap.
    let other = emit(&mut f, Opcode::Load, shared, 0, b.0, 0, word);
    emit(&mut f, Opcode::Store, shared, 0, a.0, other.0, unit);
    match case {
        Case::Captured => { emit(&mut f, Opcode::Store, shared, 0, b.0, input.0, unit); }
        Case::LifetimeEnd => {
            emit(&mut f, Opcode::StorageDead, local, slot.0, 0, 0, unit);
            emit(&mut f, Opcode::StorageLive, local, slot.0, 0, 0, unit);
        }
        _ => {}
    }
    let output = cast(&mut f);
    copy(&mut f, b, output, size);
    if case == Case::ExtraRead {
        copy(&mut f, a, output, size);
    }
    emit(&mut f, Opcode::StorageDead, local, slot.0, 0, 0, unit);
    f.set_term(bb, Terminator::Return(None));
    f.recompute_uses();
    (f, wrapped)
}

fn run(f: &Function, a: u64, b: u64) -> Vec<u8> {
    let mut mem = Memory::new();
    let data: Vec<_> = (0u8..32).map(|x| x.wrapping_mul(147) ^ 0xa5).collect();
    let base = mem.alloc(data.len(), 8);
    mem.write_bytes(base, &data).unwrap();
    eval_function_with_memory(
        f,
        &[EvalValue::Scalar(base + a), EvalValue::Scalar(base + b)],
        &Default::default(),
        &mut mem,
    ).unwrap();
    mem.read_bytes(base, data.len()).unwrap().to_vec()
}

#[test]
fn preserves_snapshot_before_overwrite_even_for_overlapping_addresses() {
    for size in [1, 2, 4, 8] {
        let (mut f, wrapped) = fixture(size, Case::Swap);
        let cases = [(8, 8), (8, 16), (8, 9), (9, 8), (1, 19)];
        let original = cases.map(|(a, b)| run(&f, a, b));
        promote_local_slots(&mut f, &mut ForwardStats::default());
        f.recompute_uses();
        verify_function(&f).unwrap();
        assert!(f.is_slot_retired(SlotId(0)));
        let mut loads = Vec::new();
        let mut stores = 0;
        for &v in &f.blocks[0].insts {
            let r = f.inst(v);
            if r.is_dead() { continue; }
            match r.op {
                Opcode::Load => loads.push(v),
                Opcode::Store => stores += 1,
                Opcode::CopyBytes => panic!("surviving stack copy"),
                _ => {}
            }
        }
        assert_eq!((loads.len(), stores), (2, 2));
        assert_eq!(f.ty(loads[0]), wrapped);
        assert_eq!(f.fact(loads[0]), ValueFact::Unknown);
        assert_eq!(cases.map(|(a, b)| run(&f, a, b)), original);
    }
}

#[test]
fn requires_one_full_save_and_restore_on_a_private_certified_word() {
    for case in [
        Case::Uncertified, Case::NonInteger, Case::MissingSave, Case::PartialSave,
        Case::ExtraRead, Case::Captured, Case::LifetimeEnd,
    ] {
        let (mut f, _) = fixture(8, case);
        let copies = |f: &Function| f.insts().iter()
            .filter(|r| !r.is_dead() && r.op == Opcode::CopyBytes).count();
        let before = copies(&f);
        promote_local_slots(&mut f, &mut ForwardStats::default());
        f.recompute_uses();
        verify_function(&f).unwrap();
        assert_eq!(copies(&f), before, "{case:?}");
        assert!(!f.is_slot_retired(SlotId(0)), "{case:?}");
    }
}
