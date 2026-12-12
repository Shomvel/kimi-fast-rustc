use super::*;
use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign, TyId};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, CalleeDecl, CallingConv, ConstData, InstRec, JumpTarget, RangeU32, StackSlotDecl,
    ValueFact,
};
use kfrc_cfg_ir::summary::FunctionSummary;

struct Provider(Function);
impl CalleeProvider for Provider {
    fn get_body(&self, sym: &str) -> Option<&Function> {
        (sym == self.0.symbol).then_some(&self.0)
    }
    fn get_summary(&self, _: &str) -> Option<&FunctionSummary> {
        None
    }
}

fn emit(f: &mut Function, b: BlockId, ty: TyId, op: Opcode, aux: u32, a: u32, c: u32) -> ValueId {
    let alias = match op {
        Opcode::SlotAddr => AliasDomain::local(aux),
        Opcode::Load | Opcode::Store | Opcode::FieldAddr => f.ptr_access_alias(ValueId(a)),
        _ => AliasDomain::NONE,
    };
    f.append_inst(
        b,
        InstRec::new(op, alias, aux, a, c),
        ty,
        ValueFact::Unknown,
    )
}

// Use a different width and tag from humantime, and unrelated symbol names.
fn fixture(payload: bool) -> (Function, Provider) {
    build(payload, false)
}

fn build(payload: bool, staged: bool) -> (Function, Provider) {
    build_sized(payload, staged, 32)
}

fn build_sized(payload: bool, staged: bool, bytes: u32) -> (Function, Provider) {
    let mut types = RecordedTypes::new();
    let word = types.intern_shape(TypeShape::Int {
        width: IntegerWidth::W64,
        signed: false,
    });
    let split_words = payload && !staged && bytes > 64;
    let data_ty = if staged || split_words {
        types.intern(
            TypeShape::Adt {
                name: "nested".into(),
            },
            Some(SizeAlign { size: 16, align: 8 }),
        )
    } else {
        word
    };
    let field_ptr = types.intern_shape(TypeShape::PlaceAddress { pointee: data_ty });
    let unit = types.intern_shape(TypeShape::Unit);
    let layout = Some(SizeAlign {
        size: u64::from(bytes),
        align: 8,
    });
    let result = types.intern(
        TypeShape::Adt {
            name: "input".into(),
        },
        layout,
    );
    types.record_result_err(result, 1);
    let flow = types.intern(
        TypeShape::Adt {
            name: "output".into(),
        },
        layout,
    );
    let input = types.intern_shape(TypeShape::PlaceAddress { pointee: result });
    let output = types.intern_shape(TypeShape::PlaceAddress { pointee: flow });
    let abi = FunctionAbi {
        args: vec![PassMode::Indirect],
        ret: PassMode::Indirect,
        c_variadic: false,
    };
    let mut helper = Function::new("adapt", abi.clone(), output, types.clone());
    let mut caller = Function::new(
        "caller",
        FunctionAbi {
            args: vec![],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        word,
        types,
    );
    let [entry, ok, err, join] = [(); 4].map(|_| helper.new_block());
    let to = |block| JumpTarget {
        block,
        args: RangeU32::EMPTY,
    };
    let addr = |f: &mut Function, block, ty, ptr| {
        let id = f.add_slot(StackSlotDecl {
            ty,
            size: bytes,
            align: 8,
            alias: AliasDomain::local(f.slots.len() as u32),
            is_indirect_ret: false,
        });
        emit(f, block, ptr, Opcode::SlotAddr, id.0, 0, 0)
    };
    let constant = |f: &mut Function, block, n| {
        let id = f.add_const(ConstData::Scalar(n));
        emit(f, block, word, Opcode::Const, id.0, 0, 0)
    };
    let transfer = |f: &mut Function, b, dst: ValueId, src: ValueId, size: ValueId| {
        let (a, n) = f.push_extra(&[dst.0, src.0, size.0]);
        let v = emit(f, b, unit, Opcode::CopyBytes, 1, a, n);
        f.inst_mut(v).flags |= inst_flags::TYPED_COPY | inst_flags::MOVED_SOURCE;
    };
    let branch = |f: &mut Function, entry, base: ValueId| {
        let tag = emit(f, entry, word, Opcode::Load, 0, base.0, 0);
        let k = constant(f, entry, 95);
        let cond = f.append_inst(
            entry,
            InstRec::binop(BinaryOp::Ne, false, tag.0, k.0),
            word,
            ValueFact::Unknown,
        );
        f.set_term(
            entry,
            Terminator::Branch {
                cond,
                then_target: to(err),
                else_target: to(ok),
            },
        );
    };
    let read = |f: &mut Function, base: ValueId, caller: bool| {
        let field = emit(f, ok, field_ptr, Opcode::FieldAddr, 8, base.0, 0);
        if split_words {
            if caller {
                constant(f, ok, 16);
            }
            emit(f, ok, word, Opcode::Load, 0, field.0, 0);
            emit(f, ok, word, Opcode::Load, 8, field.0, 0)
        } else {
            emit(f, ok, data_ty, Opcode::Load, 0, field.0, 0)
        }
    };

    let out = helper.add_param(output, ValueFact::Unknown, bytes);
    let arg = helper.add_param(input, ValueFact::Unknown, bytes);
    let tmp = addr(&mut helper, entry, result, input);
    let size = constant(&mut helper, entry, u128::from(bytes));
    transfer(&mut helper, entry, tmp, arg, size);
    branch(&mut helper, entry, arg);
    let data = payload.then(|| read(&mut helper, tmp, false));
    if staged {
        let stage = addr(&mut helper, ok, flow, output);
        let slot = helper.inst(stage).aux;
        helper.slots[slot as usize].is_indirect_ret = true;
        let field = emit(&mut helper, ok, field_ptr, Opcode::FieldAddr, 8, stage.0, 0);
        emit(
            &mut helper,
            ok,
            unit,
            Opcode::Store,
            0,
            field.0,
            data.unwrap().0,
        );
        let tag = constant(&mut helper, ok, 95);
        emit(&mut helper, ok, unit, Opcode::Store, 0, stage.0, tag.0);
        let save = emit(&mut helper, err, output, Opcode::SlotAddr, slot, 0, 0);
        transfer(&mut helper, err, save, tmp, size);
        let send = emit(&mut helper, join, output, Opcode::SlotAddr, slot, 0, 0);
        transfer(&mut helper, join, out, send, size);
    } else if bytes > 64 {
        let tag = constant(&mut helper, ok, 95);
        if let Some(high) = data {
            let low = helper.blocks[ok.index()].insts[1];
            emit(&mut helper, ok, unit, Opcode::Store, 8, out.0, low.0);
            emit(&mut helper, ok, unit, Opcode::Store, 16, out.0, high.0);
        }
        emit(&mut helper, ok, unit, Opcode::Store, 0, out.0, tag.0);
        transfer(&mut helper, err, out, tmp, size);
    } else {
        let tag = constant(&mut helper, ok, 95);
        if let Some(v) = data {
            emit(&mut helper, ok, unit, Opcode::Store, 8, out.0, v.0);
        }
        emit(&mut helper, ok, unit, Opcode::Store, 0, out.0, tag.0);
        let words = [0, 8, 16, 24]
            .map(|offset| emit(&mut helper, err, word, Opcode::Load, offset, tmp.0, 0));
        for (i, v) in words.into_iter().enumerate() {
            emit(
                &mut helper,
                err,
                unit,
                Opcode::Store,
                8 * i as u32,
                out.0,
                v.0,
            );
        }
    }
    for b in [ok, err] {
        helper.set_term(b, Terminator::Goto(to(join)));
    }
    helper.set_term(join, Terminator::Return(Some(out)));

    for _ in 0..3 {
        caller.new_block();
    }
    for symbol in ["produce", "adapt"] {
        caller.add_callee(CalleeDecl {
            symbol: symbol.into(),
            abi: if symbol == "produce" {
                FunctionAbi {
                    args: vec![],
                    ..abi.clone()
                }
            } else {
                abi.clone()
            },
            calling_conv: CallingConv::SysV,
            atomic_kind: None,
        });
    }
    let entry = if staged {
        let header = caller.new_block();
        caller.set_term(entry, Terminator::Goto(to(header)));
        emit(&mut caller, header, unit, Opcode::StorageLive, 0, 0, 0);
        header
    } else {
        entry
    };
    let src = addr(&mut caller, entry, result, input);
    let (a, n) = caller.push_extra(&[src.0]);
    emit(&mut caller, entry, input, Opcode::Call, 0, a, n);
    let flow_addr = addr(&mut caller, entry, flow, output);
    let param = addr(&mut caller, entry, result, input);
    let len = constant(&mut caller, entry, u128::from(bytes));
    transfer(&mut caller, entry, param, src, len);
    let (a, n) = caller.push_extra(&[flow_addr.0, param.0]);
    emit(&mut caller, entry, output, Opcode::Call, 1, a, n);
    emit(&mut caller, entry, unit, Opcode::StorageDead, 0, 0, 0);
    branch(&mut caller, entry, flow_addr);
    let v = if payload {
        read(&mut caller, flow_addr, true)
    } else {
        len
    };
    if staged {
        caller.set_term(ok, Terminator::Goto(to(entry)));
        caller.has_loops = true;
    } else {
        caller.set_term(ok, Terminator::Return(Some(v)));
    }
    let dst = addr(&mut caller, err, flow, output);
    transfer(&mut caller, err, dst, flow_addr, len);
    caller.set_term(err, Terminator::Return(Some(len)));
    (caller, Provider(helper))
}

#[test]
fn scalarized_success_requires_each_word_at_its_original_offset() {
    let (mut f, provider) = build_sized(true, false, 96);
    let src = f.blocks[0].insts[0];
    let lo = f.blocks[1].insts[2];
    let hi = f.blocks[1].insts[3];
    let mut swapped = provider.0.clone();
    let write = swapped.blocks[1].insts[5];
    swapped.inst_mut(write).aux = 8;
    assert_eq!(run(&mut f.clone(), &Provider(swapped)), 0);
    let mut overread = f.clone();
    overread.inst_mut(hi).aux = 16;
    assert_eq!(run(&mut overread, &provider), 0);
    assert_eq!(run(&mut f, &provider), 1);
    kfrc_cfg_ir::verify::verify_function(&f).unwrap();
    for (v, offset) in [(lo, 8), (hi, 16)] {
        assert!(loads(&f, v, src, offset));
        assert_eq!(f.inst(v).alias, f.ptr_access_alias(src));
    }
}

#[test]
fn a_bulk_residual_must_copy_the_entire_input() {
    let (mut f, provider) = build_sized(false, false, 96);
    let mut short = provider.0.clone();
    let send = short.blocks[2].insts[0];
    let r = short.inst(send);
    // Reuse the dominating tag literal to change only the transfer length.
    let len = short.blocks[0].insts[4];
    assert_eq!(literal(&short, len), Some(95));
    short.set_extra_arg(r.a as usize + 2, len.0);
    assert_eq!(run(&mut f.clone(), &Provider(short)), 0);
    let src = f.blocks[0].insts[0];
    assert_eq!(run(&mut f, &provider), 1);
    kfrc_cfg_ir::verify::verify_function(&f).unwrap();
    let &[dst, send] = f.blocks[2].insts.as_slice() else {
        panic!()
    };
    assert_eq!(copy(&f, send, 96), Some((dst, src)));
    assert!(
        f.blocks[..2]
            .iter()
            .flat_map(|b| &b.insts)
            .all(|&v| f.inst(v).is_dead() || f.inst(v).op != Opcode::CopyBytes)
    );
}

#[test]
fn forwards_the_typed_field_before_the_backedge() {
    let (mut f, provider) = build(true, true);
    let src = f.blocks[3].insts[1];
    let field = f.blocks[1].insts[0];
    let load = f.blocks[1].insts[1];
    let ty = f.ty(load);
    assert_eq!(run(&mut f, &provider), 1);
    kfrc_cfg_ir::verify::verify_function(&f).unwrap();
    assert!(f.has_loops);
    assert!(payload_load(&f, src, field, load));
    assert_eq!(f.ty(load), ty);
    for v in [field, load] {
        assert_eq!(f.inst(v).alias, f.ptr_access_alias(src));
    }
    let &[dst, transfer] = f.blocks[2].insts.as_slice() else {
        panic!()
    };
    assert_eq!(copy(&f, transfer, 32), Some((dst, src)));
}

#[test]
fn staged_result_requires_identical_storage_and_fresh_production() {
    let (caller, provider) = build(true, true);
    let helper = &provider.0;
    let ok = &helper.blocks[1].insts;
    for (v, aux) in [
        (ok[3], 16),
        (helper.blocks[2].insts[0], 0),
        (helper.blocks[3].insts[0], 0),
        (ok[6], 8),
    ] {
        let mut h = helper.clone();
        h.inst_mut(v).aux = aux;
        assert!(summarize(&h).is_none());
    }
    let mut f = caller.clone();
    f.slots[0].is_indirect_ret = true;
    assert_eq!(run(&mut f, &provider), 0);
    let mut f = caller.clone();
    f.inst_mut(caller.blocks[3].insts[0]).aux = 1;
    assert_eq!(run(&mut f, &provider), 0);
    let mut f = caller.clone();
    f.inst_mut(caller.blocks[1].insts[1]).flags |= inst_flags::PINNED;
    assert_eq!(run(&mut f, &provider), 0);
}

#[test]
fn forwards_only_initialized_words_and_keeps_the_residual_copy() {
    for payload in [false, true] {
        let (mut f, provider) = fixture(payload);
        let src = f.blocks[0].insts[0];
        assert_eq!(run(&mut f, &provider), 1);
        kfrc_cfg_ir::verify::verify_function(&f).unwrap();
        assert_eq!(f.slots.len(), 2);
        let live = |op| {
            f.insts()
                .iter()
                .filter(|r| !r.is_dead() && r.op == op)
                .count()
        };
        assert_eq!(live(Opcode::Call), 1);
        assert_eq!(live(Opcode::CopyBytes), 1);
        assert_eq!(live(Opcode::StorageDead), 0);
        assert_eq!(live(Opcode::Load), 1 + usize::from(payload));
        for (i, b) in f.blocks[..2].iter().enumerate() {
            for &v in &b.insts {
                if f.inst(v).op == Opcode::Load {
                    assert!(loads(&f, v, src, i as u32 * 8));
                    assert_eq!(f.inst(v).alias, AliasDomain::local(0));
                }
            }
        }
        let &[dst, transfer] = f.blocks[2].insts.as_slice() else {
            panic!()
        };
        assert_eq!(copy(&f, transfer, 32), Some((dst, src)));
        assert_eq!(f.inst(transfer).flags, inst_flags::PINNED);
    }
}

#[test]
fn shared_success_requires_no_payload_read() {
    for payload in [false, true] {
        let (mut f, provider) = fixture(payload);
        f.set_term(
            BlockId(2),
            Terminator::Goto(JumpTarget {
                block: BlockId(1),
                args: RangeU32::EMPTY,
            }),
        );
        assert_eq!(run(&mut f, &provider), u32::from(!payload));
    }
}

#[test]
fn rejects_changed_bytes_effects_or_observers() {
    let (caller, provider) = fixture(true);
    let helper = &provider.0;
    let ok = &helper.blocks[1].insts;
    let err = &helper.blocks[2].insts;
    let entry = &caller.blocks[0].insts;
    {
        let mut h = helper.clone();
        let tag = ok[2];
        h.inst_mut(tag).aux = helper.inst(helper.blocks[0].insts[1]).aux;
        assert!(summarize(&h).is_none());
    }
    for (v, offset) in [(ok[0], 16), (ok[3], 16), (err[2], 8), (err[7], 16)] {
        let mut h = helper.clone();
        h.inst_mut(v).aux = offset;
        assert!(summarize(&h).is_none());
    }
    let mut h = helper.clone();
    h.inst_mut(err[0]).flags |= inst_flags::PINNED;
    assert!(summarize(&h).is_none());
    let mut h = helper.clone();
    h.append_inst(
        BlockId(1),
        helper.inst(ok[3]),
        helper.ty(ok[3]),
        ValueFact::Unknown,
    );
    assert!(summarize(&h).is_none());

    let mut f = caller.clone();
    f.inst_mut(entry[9]).aux = caller.inst(entry[4]).aux;
    assert_eq!(run(&mut f, &provider), 0);
    for &v in &[entry[0], entry[8]] {
        let mut f = caller.clone();
        f.append_inst(BlockId(1), caller.inst(v), caller.ty(v), ValueFact::Unknown);
        assert_eq!(run(&mut f, &provider), 0);
    }
    let mut f = caller.clone();
    f.set_term(
        BlockId(1),
        Terminator::Goto(JumpTarget {
            block: BlockId(2),
            args: RangeU32::EMPTY,
        }),
    );
    assert_eq!(run(&mut f, &provider), 0);
}
