use super::*;
use kfrc_body::{FunctionAbi, IntegerWidth, Mutability, RecordedTypes, SizeAlign};
use kfrc_cfg_ir::eval::{EvalValue, Memory, eval_function_with_memory};
use kfrc_cfg_ir::ir::{ConstData, StackSlotDecl};
use kfrc_cfg_ir::verify::verify_function;

/// Incoming and outgoing raw pointers may be unaligned, and the complete copy
/// is observable including bytes that have no separate field access.
fn copy_through_tagged_slot(bytes: u32, byte_tag: bool, write_fields: bool) -> (Function, ValueId) {
    let mut tys = RecordedTypes::new();
    let byte = tys.intern_int(IntegerWidth::W8, false);
    let word = tys.intern_int(IntegerWidth::W64, false);
    let tag = if byte_tag { byte } else { word };
    let unit = tys.intern_unit();
    let ptr = tys.intern_thin_ptr(byte, Mutability::Mut);
    let record = tys.intern(
        TypeShape::Array {
            element: byte,
            length: u64::from(bytes),
        },
        Some(SizeAlign {
            size: u64::from(bytes),
            align: 1,
        }),
    );
    let mut f = Function::new(
        "copy_through_tagged_slot",
        FunctionAbi::direct(2),
        tag,
        tys,
    );
    let src = f.add_param(ptr, ValueFact::Unknown, 0);
    let dst = f.add_param(ptr, ValueFact::Unknown, 0);
    let bb = f.new_block();
    let alias = AliasDomain::local(0);
    let slot = f.add_slot(StackSlotDecl::new(record, bytes, 1, alias));
    let tmp = f.emit(bb, InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0), ptr);
    let c = f.add_const(ConstData::Scalar(bytes.into()));
    let n = f.append_inst(
        bb,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
        word,
        ValueFact::Const(bytes.into()),
    );
    let copy = |f: &mut Function, d: ValueId, s: ValueId| {
        let (start, len) = f.push_extra(&[d.0, s.0, n.0]);
        f.emit(bb, InstRec::new(Opcode::CopyBytes, AliasDomain::NONE, 1, start, len), unit)
    };
    let first = copy(&mut f, tmp, src);
    if write_fields {
        // Two live word fields plus a byte tag leave less than half the
        // copy unobserved, even though its word fields start at odd offsets.
        for off in [1, 9] {
            f.emit_store(bb, alias, tmp, off, n, word);
        }
    }
    let value = f.emit_load(bb, alias, tmp, 0, tag);
    copy(&mut f, dst, tmp);
    f.set_term(bb, Terminator::Return(Some(value)));
    f.recompute_uses();
    (f, first)
}

#[test]
fn keep_fragmented_copy_without_losing_unpromoted_bytes() {
    for (bytes, byte_tag, write_fields, retain) in [
        (32, true, false, true),   // sparse fields, off-boundary gap
        (32, false, false, false), // sparse fields, aligned gap
        (32, true, true, false),   // dense unaligned fields
        (16, true, false, false),  // single-vector return
    ] {
        let (mut f, copy) = copy_through_tagged_slot(bytes, byte_tag, write_fields);
        let graph = SlotGraph::new(&f);
        sroa_split_slot_copies_and_pairs(&mut f, &mut ForwardStats::default(), &graph.dom.rpo);
        assert_eq!(!f.inst(copy).is_dead(), retain);
        promote_local_slots_once(&mut f, &mut ForwardStats::default(), &graph);
        f.recompute_uses();
        verify_function(&f).unwrap();
        let data: Vec<_> = (0..bytes)
            .map(|i| (i.wrapping_mul(151) + 233) as u8)
            .collect();
        for offset in 0..4 {
            let mut mem = Memory::new();
            let from = mem.alloc(data.len() + offset, 1) + offset as u64;
            let to = mem.alloc(data.len() + 4, 1);
            mem.write_bytes(from, &data).unwrap();
            mem.write_bytes(to, &vec![0xa7; data.len() + 4]).unwrap();
            let value = eval_function_with_memory(
                &f,
                &[EvalValue::Scalar(from), EvalValue::Scalar(to + 2)],
                &Default::default(),
                &mut mem,
            )
            .unwrap()
            .value;
            let expected = if byte_tag {
                u64::from(data[0])
            } else {
                u64::from_le_bytes(data[..8].try_into().unwrap())
            };
            assert_eq!(value, EvalValue::Scalar(expected));
            let mut expected_data = data.clone();
            if write_fields {
                for off in [1, 9] {
                    expected_data[off..off + 8].copy_from_slice(&u64::from(bytes).to_le_bytes());
                }
            }
            assert_eq!(mem.read_bytes(to + 2, data.len()).unwrap(), expected_data);
            assert_eq!(mem.read_bytes(to, 2).unwrap(), [0xa7, 0xa7]);
            assert_eq!(
                mem.read_bytes(to + 2 + data.len() as u64, 2).unwrap(),
                [0xa7, 0xa7]
            );
        }
    }
}

/// Store the pair, then overwrite one field and read the other. Changing the
/// source order or silently losing the upper bits changes the returned value.
#[test]
fn reordered_word_fields_are_promoted_in_physical_order() {
    use kfrc_body::{AggregateLayout, FieldLayout};
    for offsets in [[0u64, 8], [8, 0]] {
        for read_high in [false, true] {
            let mut tys = RecordedTypes::new();
            let size = 16;
            let lane = tys.intern_int(IntegerWidth::W64, false);
            let reference = tys.intern_thin_ref(lane, Mutability::Not);
            let aggregate = tys.intern(
                TypeShape::Tuple(vec![reference, lane]),
                Some(SizeAlign {
                    size,
                    align: size / 2,
                }),
            );
            tys.aggregates.insert(
                aggregate,
                AggregateLayout {
                    fields: vec![
                        FieldLayout {
                            offset: offsets[0],
                            ty: reference,
                        },
                        FieldLayout {
                            offset: offsets[1],
                            ty: lane,
                        },
                    ],
                    variants: vec![],
                },
            );
            let ptr = tys.intern(
                TypeShape::PlaceAddress { pointee: aggregate },
                Some(SizeAlign { size: 8, align: 8 }),
            );
            let unit = tys.intern_unit();
            let mut f = Function::new(
                "mixed_width",
                FunctionAbi::direct(2),
                lane,
                tys,
            );
            let a = f.add_param(reference, ValueFact::NonNull, 0);
            let b = f.add_param(lane, ValueFact::Unknown, 0);
            let bb = f.new_block();
            let alias = AliasDomain::local(0);
            let slot = f.add_slot(StackSlotDecl::new(aggregate, size as u32, (size / 2) as u32, alias));
            let addr = f.emit(bb, InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0), ptr);
            let (start, len) = f.push_extra(&[a.0, b.0]);
            let init = f.emit(
                bb,
                InstRec::new(Opcode::MakeAggregate, AliasDomain::NONE, 0, start, len),
                aggregate,
            );
            f.emit_store(bb, alias, addr, 0, init, unit);
            let offset = if read_high { size as u32 / 2 } else { 0 };
            f.emit_store(bb, alias, addr, size as u32 / 2 - offset, a, unit);
            let r = f.emit_load(bb, alias, addr, offset, lane);
            f.set_term(bb, Terminator::Return(Some(r)));
            f.recompute_uses();
            promote_local_slots(&mut f, &mut ForwardStats::default());
            f.recompute_uses();
            verify_function(&f).unwrap();
            assert!(f.is_slot_retired(slot));
            let args = [EvalValue::Scalar(37), EvalValue::Scalar(53)];
            let value =
                eval_function_with_memory(&f, &args, &Default::default(), &mut Memory::new())
                    .unwrap()
                    .value;
            assert_eq!(value, args[usize::from(offsets[0] != u64::from(offset))]);
        }
    }
}

#[test]
fn only_private_typed_copies_can_drop_demand_free_bytes() {
    for (typed, outgoing, narrowed) in [(true,false,true),(true,true,false),(false,false,false)] {
        let (mut f, first) = copy_through_tagged_slot(32,true,false);
        if typed {f.inst_mut(first).flags |= kfrc_cfg_ir::ir::inst_flags::TYPED_COPY;}
        let raw = *f.blocks[0].insts.last().unwrap();
        if !outgoing { f.mark_dead(raw); }
        let rpo = f.compute_rpo();
        super::super::byte_demand::narrow_private_copies(&mut f, &rpo);
        assert_eq!(f.inst(first).is_dead(), narrowed);
        let mut memory = Memory::new();
        let from = memory.alloc(32,1);
        let to = memory.alloc(32,1);
        let bytes: Vec<u8> = (0..32).map(|x| 131u8.wrapping_add(x*3)).collect();
        memory.write_bytes(from,&bytes).unwrap();
        let ret=eval_function_with_memory(&f,&[EvalValue::Scalar(from),EvalValue::Scalar(to)],&Default::default(),&mut memory).unwrap();
        assert_eq!(ret.value,EvalValue::Scalar(131));
        if outgoing {assert_eq!(memory.read_bytes(to,32).unwrap(),bytes);}
    }
}

#[test]
fn a_split_copy_keeps_the_source_and_destination_domains_separate() {
    for source in [AliasDomain::unique(1), AliasDomain::NONE, AliasDomain::frozen(0)] {
        let (mut f, first) = copy_through_tagged_slot(32, true, false);
        let src = f.param_values[0];
        f.inst_mut(src).alias = source;
        f.inst_mut(first).flags |= kfrc_cfg_ir::ir::inst_flags::TYPED_COPY;
        f.inst_mut(first).alias = AliasDomain::SHARED_UNKNOWN;
        let raw = *f.blocks[0].insts.last().unwrap();
        f.mark_dead(raw);
        let field = *f.blocks[0].insts.iter().find(|&&v| f.inst(v).op == Opcode::Load).unwrap();
        f.inst_mut(field).alias = AliasDomain::SHARED_UNKNOWN;
        let rpo = f.compute_rpo();
        super::super::byte_demand::narrow_private_copies(&mut f, &rpo);
        assert!(f.inst(first).is_dead());
        let store = f.blocks[0].insts.iter().map(|&v| f.inst(v))
            .find(|r| r.op == Opcode::Store).unwrap();
        let load = f.inst(ValueId(store.b));
        assert_eq!(store.alias, AliasDomain::local(0));
        assert_eq!((load.op, load.a), (Opcode::Load, src.0));
        assert_eq!(load.alias, if source.is_none() { AliasDomain::SHARED_UNKNOWN } else { source });
    }
}

#[test]
fn a_move_reader_stops_at_source_reinitialization() {
    for boundary in 0..=5 {
        let (mut f,site)=copy_through_tagged_slot(32,false,false);
        let raw=*f.blocks[0].insts.last().unwrap();
        f.mark_dead(raw);
        let base_args=f.inst(site);
        let tmp=ValueId(f.extra_slice(base_args.a,3)[0]); let size=ValueId(f.extra_slice(base_args.a,3)[2]);
        let mut slot=f.slots[0].clone();slot.alias=AliasDomain::local(1);
        let id=f.add_slot(slot);
        let addr=f.alloc_inst(InstRec::new(Opcode::SlotAddr,AliasDomain::local(1),id.0,0,0),f.ty(tmp),ValueFact::NonNull);
        let write=|f:&mut Function| f.alloc_value(InstRec::store(AliasDomain::local(1), addr, 0, size), f.ty(site));
        let put=write(&mut f);
        let i=f.blocks[0].insts.iter().position(|v|*v==site).unwrap();
        f.blocks[0].insts.splice(i..i,[addr,put]);
        f.extra[base_args.a as usize+1]=addr.0;
        f.inst_mut(site).flags|=kfrc_cfg_ir::ir::inst_flags::TYPED_COPY|kfrc_cfg_ir::ir::inst_flags::MOVED_SOURCE;
        let field=*f.blocks[0].insts.iter().find(|v| f.inst(**v).op==Opcode::Load).unwrap();
        if boundary != 0 {
            let val=if boundary==1 {write(&mut f)} else {
                let op=if boundary%2==0 {Opcode::StorageDead} else {Opcode::StorageLive};
                let slot=if boundary<4 {id.0} else {0};
                f.alloc_value(InstRec::new(op,AliasDomain::local(slot),slot,0,0), f.ty(site))
            };
            f.blocks[0].insts.insert(i+3,val);
        }
        let rpo = f.compute_rpo();
        super::super::byte_demand::narrow_private_copies(&mut f, &rpo);
        assert_eq!(f.inst(field).a==addr.0,boundary==0);
    }
}

#[test]
fn typed_subcopies_beyond_the_64_byte_bitmap_remain_complete() {
    for off in [48, 63, 64, 96, 128] {
        let (mut f,site)=copy_through_tagged_slot(32,true,false);
        f.slots[0].size=off+32;
        let r=f.inst(site);
        let root=ValueId(f.extra_slice(r.a,r.b)[0]);
        let field=f.alloc_value(InstRec::field_addr(AliasDomain::local(0), root, off), f.ty(root));
        let pos=f.blocks[0].insts.iter().position(|&v| v==site).unwrap();
        f.blocks[0].insts.insert(pos,field);
        f.extra[r.a as usize]=field.0;
        f.inst_mut(site).flags|=kfrc_cfg_ir::ir::inst_flags::TYPED_COPY;
        let rpo = f.compute_rpo();
        super::super::byte_demand::narrow_private_copies(&mut f, &rpo);
        assert!(!f.inst(site).is_dead(),"raw observers retain every copied byte at {off}");
    }
}

#[test]
fn partly_initialized_wide_payload_keeps_both_words_at_a_join() {
    for signed in [false, true] {
        let mut types = RecordedTypes::new();
        let ty = types.intern_int(IntegerWidth::W128, signed);
        let flag = types.intern_bool();
        let ptr = types.intern(
            TypeShape::PlaceAddress { pointee: ty },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let unit = types.intern_unit();
        let mut f = Function::new(
            "wide_payload",
            FunctionAbi::direct(2),
            ty,
            types,
        );
        let cond = f.add_param(flag, ValueFact::Unknown, 0);
        let payload = f.add_param(ty, ValueFact::Unknown, 0);
        let [entry, initialize, join, read, empty] = std::array::from_fn(|_| f.new_block());
        let alias = AliasDomain::local(0);
        let slot = f.add_slot(StackSlotDecl::new(ty, 16, 16, alias));
        let addr = f.emit(entry, InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0), ptr);
        let edge = |block| JumpTarget::empty(block);
        f.set_term(entry, Terminator::branch(cond, edge(initialize), edge(join)));
        f.emit_store(initialize, alias, addr, 0, payload, unit);
        f.set_term(initialize, Terminator::Goto(edge(join)));
        f.set_term(join, Terminator::branch(cond, edge(read), edge(empty)));
        let loaded = f.emit_load(read, alias, addr, 0, ty);
        f.set_term(read, Terminator::Return(Some(loaded)));
        let zero = f.add_const(ConstData::Scalar(0));
        let zero = f.emit(empty, InstRec::new(Opcode::Const, AliasDomain::NONE, zero.0, 0, 0), ty);
        f.set_term(empty, Terminator::Return(Some(zero)));
        f.analyze_cfg_and_escapes();
        verify_function(&f).unwrap();
        let old = f.clone();
        promote_local_slots(&mut f, &mut ForwardStats::default());
        verify_function(&f).unwrap();
        for present in [0, 1] {
            let args = [
                EvalValue::Scalar(present),
                EvalValue::Scalar128((1u128 << 127) | 19),
            ];
            let run = |f: &Function| {
                eval_function_with_memory(f, &args, &HashMap::default(), &mut Memory::new())
                    .unwrap()
                    .value
            };
            assert_eq!(run(&f), run(&old));
        }
    }
}

/// Two fieldless constructors and an integer niche all return through
/// the same slot. Their physical tags differ from both variant indices.
#[test]
fn promote_whole_enum_tags_only_with_initialized_inputs() {
    use crate::reducers::{emit_scalar_const, plain_target as edge};
    use kfrc_body::{EnumLayout, FieldLayout, TagEncoding};
    use kfrc_cfg_ir::ir::inst_flags;

    for (width, signed_literals) in [
        IntegerWidth::W8,
        IntegerWidth::W16,
        IntegerWidth::W32,
        IntegerWidth::W64,
    ]
    .into_iter()
    .flat_map(|w| [(w, false), (w, true)])
    {
        let mut types = RecordedTypes::new();
        let size = u64::from(width.bits(64) / 8);
        let niche = 1u64 << (width.bits(64) - 1);
        let sa = Some(SizeAlign { size, align: size });
        let word = types.intern(
            TypeShape::Int {
                width,
                signed: false,
            },
            sa,
        );
        let unit = types.intern_unit();
        let signed = types.intern(
            TypeShape::Int {
                width,
                signed: true,
            },
            sa,
        );
        let inner = types.intern(
            TypeShape::Adt {
                name: "Inner".into(),
            },
            sa,
        );
        let outer = types.intern(
            TypeShape::Adt {
                name: "MaybeInner".into(),
            },
            sa,
        );
        let tag = Some(FieldLayout {
            ty: word,
            offset: 0,
        });
        types.record_semantic_enum(inner, vec![7, 51]);
        types.record_semantic_enum(outer, vec![0, 1]);
        types.enums.insert(
            inner,
            EnumLayout {
                tag,
                encoding: TagEncoding::Direct {
                    discriminants: vec![7, 51],
                },
            },
        );
        types.enums.insert(
            outer,
            EnumLayout {
                tag,
                encoding: TagEncoding::Niche {
                    untagged_variant: 0,
                    niche_variants: 1..=1,
                    niche_start: niche.into(),
                },
            },
        );
        let ptr = types.intern(
            TypeShape::PlaceAddress { pointee: outer },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut f = Function::new(
            "enum_join",
            FunctionAbi::direct(1),
            outer,
            types,
        );
        let input = f.add_param(word, ValueFact::Unknown, 0);
        let [entry, left, right, other, join] = std::array::from_fn(|_| f.new_block());
        let alias = AliasDomain::local(0);
        let slot = f.add_slot(StackSlotDecl::new(outer, size as u32, size as u32, alias));
        let addr = f.emit(entry, InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0), ptr);
        f.set_term(
            entry,
            Terminator::Switch {
                discriminant: input,
                cases: vec![(0, edge(left)), (1, edge(right))],
                otherwise: edge(other),
            },
        );
        for (idx, b) in [left, right, other].into_iter().enumerate() {
            let v = if signed_literals {
                // Memory strips sign extension even when all incoming
                // values already have the same signed integer type.
                let bits = [7, 51, niche.wrapping_neg()][idx];
                emit_scalar_const(&mut f, b, bits, signed)
            } else if b == other {
                emit_scalar_const(&mut f, b, niche, word)
            } else {
                f.append_inst(
                    b,
                    InstRec::new(Opcode::MakeVariant, AliasDomain::NONE, idx as u32, 0, 0),
                    inner,
                    ValueFact::KnownVariant(idx as u32),
                )
            };
            f.emit_store(b, alias, addr, 0, v, unit);
            f.set_term(b, Terminator::Goto(edge(join)));
        }
        let read = f.emit_load(join, alias, addr, 0, outer);
        f.set_term(join, Terminator::Return(Some(read)));
        f.analyze_cfg_and_escapes();
        verify_function(&f).unwrap();

        let mut promoted = f.clone();
        promote_local_slots(&mut promoted, &mut ForwardStats::default());
        verify_function(&promoted).unwrap();
        assert!(promoted.is_slot_retired(slot));
        for mut ir in [f.clone(), promoted] {
            crate::lowering::lower_data_to_lir_in_place(&mut ir, false);
            verify_function(&ir).unwrap();
            for (arg, expect) in [(0, 7), (1, 51), (2, niche)] {
                let r = kfrc_cfg_ir::eval::eval_function(
                    &ir,
                    &[EvalValue::Scalar(arg)],
                    &HashMap::default(),
                )
                .unwrap();
                assert_eq!(r.value, EvalValue::Scalar(expect));
            }
        }
        let refuse = |mut ir: Function| {
            ir.analyze_cfg_and_escapes();
            promote_local_slots(&mut ir, &mut ForwardStats::default());
            assert!(!ir.is_slot_retired(slot));
        };
        let mut pinned = f.clone();
        pinned.inst_mut(read).flags |= inst_flags::PINNED;
        refuse(pinned);
        let mut reset = f.clone();
        reset.emit(other, InstRec::new(Opcode::StorageLive, alias, slot.0, 0, 0), unit);
        refuse(reset);
        let mut missing = f;
        let store = missing.blocks[other.index()].insts.pop().unwrap();
        missing.inst_mut(store).mark_dead();
        refuse(missing);
    }
}

#[test]
fn conflicting_copy_layouts_prefer_more_fields_then_source_types() {
    let (mut f, _) = copy_through_tagged_slot(16, true, false);
    let byte = f.types.intern_int(IntegerWidth::W8, false);
    let word = f.types.intern_int(IntegerWidth::W64, false);
    let float = f.types.intern_float(64);
    let coarse = vec![(0, 8, word), (8, 8, float)];
    let other = vec![(8, 8, word), (0, 1, byte)];
    let fine = vec![(0, 1, byte), (1, 1, byte), (8, 8, word)];
    let conflict = vec![(0, 1, byte), (0, 8, float)];
    assert_eq!(copy_fields(coarse.clone(), other, false), Some(coarse.clone()));
    assert_eq!(copy_fields(coarse, fine.clone(), false), Some(fine));
    assert!(copy_fields(conflict, vec![], true).is_none());

    let mut policy = SplitPolicy::new(&mut f);
    policy.aligned_gaps = true;
    let plan = policy.fill_gaps(vec![(0, 1, byte)], 16, 8);
    let spans: Vec<_> = plan.iter().map(|&(off, n, _)| (off, n)).collect();
    assert_eq!(spans, [(0, 1), (1, 1), (2, 2), (4, 4), (8, 8)]);
}

#[test]
fn a_cold_address_use_materializes_before_the_first_load() {
    let mut types = RecordedTypes::new();
    let ty = types.intern_int(IntegerWidth::W64, false);
    let ptr = types.intern_thin_ptr(ty, Mutability::Mut);
    let flag = types.intern_bool();
    let unit = types.intern_unit();
    let mut f = Function::new("cold_slot", FunctionAbi::direct(2), ty, types);
    let value = f.add_param(ty, ValueFact::Unknown, 0);
    let cond = f.add_param(flag, ValueFact::Unknown, 1);
    let [entry, hot, cold] = std::array::from_fn(|_| f.new_block());
    let local = AliasDomain::local(0);
    let slot = f.add_slot(StackSlotDecl::new(ty, 8, 8, local));
    let addr = f.emit_slot_addr(entry, slot, local, ptr);
    let store = f.emit_store(entry, local, addr, 0, value, unit);
    f.set_term(entry, Terminator::branch(cond, JumpTarget::empty(hot), JumpTarget::empty(cold)));
    let forwarded = f.emit_load(hot, local, addr, 0, ty);
    f.set_term(hot, Terminator::Return(Some(forwarded)));
    let selected = f.emit(cold, InstRec::select(cond, addr, addr), ptr);
    let loaded = f.emit_load(cold, local, selected, 0, ty);
    f.set_term(cold, Terminator::Return(Some(loaded)));
    f.blocks[cold.index()].is_cold = true;
    let graph = SlotGraph::new(&f);
    assert!(promote_local_slots_once(&mut f, &mut ForwardStats::default(), &graph));
    verify_function(&f).unwrap();
    assert!(f.inst(store).is_dead());
    assert_eq!(f.inst(forwarded).op, Opcode::Copy);
    let head = &f.blocks[cold.index()].insts[..2];
    assert_eq!(f.inst(head[0]).op, Opcode::SlotAddr);
    assert_eq!(f.inst(head[1]).op, Opcode::Store);
    assert_eq!(f.inst(head[1]).b, value.0);
    for take_hot in [0, 1] {
        let args = [EvalValue::Scalar(0x8080), EvalValue::Scalar(take_hot)];
        let result = eval_function_with_memory(&f, &args, &HashMap::default(), &mut Memory::new()).unwrap();
        assert_eq!(result.value, args[0]);
    }
}

#[test]
fn retire_only_the_markers_of_the_promoted_slot() {
    let mut types = RecordedTypes::new();
    let ty = types.intern_int(IntegerWidth::W64, false);
    let unit = types.intern_unit();
    let ptr = types.intern_thin_ptr(ty, Mutability::Mut);
    let mut f = Function::new("slot_markers", FunctionAbi::direct(0), unit, types);
    let bb = f.new_block();
    let [gone, keep] = [0, 1].map(|i| {
        let alias = AliasDomain::local(i);
        let slot = f.add_slot(StackSlotDecl::new(ty, 8, 8, alias));
        f.slots[slot.index()].is_indirect_ret = i == 1;
        let live = f.emit(bb, InstRec::new(Opcode::StorageLive, alias, slot.0, 0, 0), unit);
        let addr = f.emit_slot_addr(bb, slot, alias, ptr);
        let escape = f.emit(bb, InstRec::new(Opcode::Escape, alias, 0, addr.0, 0), unit);
        let dead = f.emit(bb, InstRec::new(Opcode::StorageDead, alias, slot.0, 0, 0), unit);
        [live, escape, dead]
    });
    f.set_term(bb, Terminator::Return(None));
    let graph = SlotGraph::new(&f);
    assert!(promote_local_slots_once(&mut f, &mut ForwardStats::default(), &graph));
    assert!(gone.iter().all(|&v| f.inst(v).is_dead()));
    assert!(keep.iter().all(|&v| !f.inst(v).is_dead()));
}

#[test]
fn slice_sroa_80b_nested_zip_struct_and_copy_chain() {
    use kfrc_body::{AggregateLayout, FieldLayout};
    let mut tys = RecordedTypes::new();
    let u64_ty = tys.intern_int(IntegerWidth::W64, false);
    let u8_ty = tys.intern_int(IntegerWidth::W8, false);
    let ptr_u8 = tys.intern_thin_ptr(u8_ty, Mutability::Mut);
    let slice_pointee = tys.intern(TypeShape::Slice { element: u8_ty }, None);
    let slice_u8 = tys.intern(
        TypeShape::Reference {
            pointee: slice_pointee,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 16, align: 8 }),
    );
    let iter_ty = tys.intern(
        TypeShape::Tuple(vec![ptr_u8, ptr_u8]),
        Some(SizeAlign { size: 16, align: 8 }),
    );
    tys.aggregates.insert(
        iter_ty,
        AggregateLayout {
            fields: vec![
                FieldLayout { offset: 0, ty: ptr_u8 },
                FieldLayout { offset: 8, ty: ptr_u8 },
            ],
            variants: vec![],
        },
    );
    let chunks_ty = tys.intern(
        TypeShape::Tuple(vec![slice_u8, slice_u8, u64_ty]),
        Some(SizeAlign { size: 40, align: 8 }),
    );
    tys.aggregates.insert(
        chunks_ty,
        AggregateLayout {
            fields: vec![
                FieldLayout { offset: 0, ty: slice_u8 },
                FieldLayout { offset: 16, ty: slice_u8 },
                FieldLayout { offset: 32, ty: u64_ty },
            ],
            variants: vec![],
        },
    );
    let zip_ty = tys.intern(
        TypeShape::Tuple(vec![iter_ty, chunks_ty, u64_ty, u64_ty, u64_ty]),
        Some(SizeAlign { size: 80, align: 8 }),
    );
    tys.aggregates.insert(
        zip_ty,
        AggregateLayout {
            fields: vec![
                FieldLayout { offset: 0, ty: iter_ty },
                FieldLayout { offset: 16, ty: chunks_ty },
                FieldLayout { offset: 56, ty: u64_ty },
                FieldLayout { offset: 64, ty: u64_ty },
                FieldLayout { offset: 72, ty: u64_ty },
            ],
            variants: vec![],
        },
    );
    let zip_ptr = tys.intern(
        TypeShape::PlaceAddress { pointee: zip_ty },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let unit = tys.intern_unit();
    let mut orig = Function::new("zip_80b_sroa", FunctionAbi::direct(3), u64_ty, tys);
    let p0 = orig.add_param(ptr_u8, ValueFact::NonNull, 0);
    let p1 = orig.add_param(ptr_u8, ValueFact::NonNull, 0);
    let n = orig.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb = orig.new_block();

    let a0 = AliasDomain::local(0);
    let a1 = AliasDomain::local(1);
    let s0 = orig.add_slot(StackSlotDecl::new(zip_ty, 80, 8, a0));
    let s1 = orig.add_slot(StackSlotDecl::new(zip_ty, 80, 8, a1));
    let addr0 = orig.emit_slot_addr(bb, s0, a0, zip_ptr);
    let addr1 = orig.emit_slot_addr(bb, s1, a1, zip_ptr);

    let c4 = orig.emit_scalar(bb, 4, u64_ty);
    let c0 = orig.emit_scalar(bb, 0, u64_ty);
    let c80 = orig.emit_scalar(bb, 80, u64_ty);
    let (es_iter, el_iter) = orig.push_extra(&[p0.0, p1.0]);
    let mk_iter = orig.emit(bb, InstRec::new(Opcode::MakeAggregate, AliasDomain::NONE, 0, es_iter, el_iter), iter_ty);
    let mk_slice_v = orig.emit(bb, InstRec::new(Opcode::MakeSlice, AliasDomain::NONE, 0, p1.0, n.0), slice_u8);
    let mk_slice_r = orig.emit(bb, InstRec::new(Opcode::MakeSlice, AliasDomain::NONE, 0, p0.0, c0.0), slice_u8);
    let (es_ch, el_ch) = orig.push_extra(&[mk_slice_v.0, mk_slice_r.0, c4.0]);
    let mk_chunks = orig.emit(bb, InstRec::new(Opcode::MakeAggregate, AliasDomain::NONE, 0, es_ch, el_ch), chunks_ty);
    let (es_zip, el_zip) = orig.push_extra(&[mk_iter.0, mk_chunks.0, c0.0, n.0, n.0]);
    let mk_zip = orig.emit(bb, InstRec::new(Opcode::MakeAggregate, AliasDomain::NONE, 0, es_zip, el_zip), zip_ty);
    orig.emit_store(bb, a0, addr0, 0, mk_zip, unit);
    let (es_cp, el_cp) = orig.push_extra(&[addr1.0, addr0.0, c80.0]);
    orig.emit(bb, InstRec::new(Opcode::CopyBytes, AliasDomain::NONE, 1, es_cp, el_cp), unit);

    let chunk_sz = orig.emit_load(bb, a1, addr1, 48, u64_ty);
    let len_v = orig.emit_load(bb, a1, addr1, 64, u64_ty);
    let slice_len = orig.emit_load(bb, a1, addr1, 24, u64_ty);
    let s_ab = orig.emit_binop(bb, BinaryOp::Add, chunk_sz, len_v, u64_ty);
    let total = orig.emit_binop(bb, BinaryOp::Add, s_ab, slice_len, u64_ty);
    orig.set_term(bb, Terminator::Return(Some(total)));
    orig.recompute_uses();
    verify_function(&orig).unwrap();

    let mut opt = orig.clone();
    promote_local_slots(&mut opt, &mut ForwardStats::default());
    opt.recompute_uses();
    verify_function(&opt).unwrap();
    assert!(opt.is_slot_retired(s0), "source 80B Zip slot must retire");
    assert!(opt.is_slot_retired(s1), "copied 80B Zip slot must retire");

    for n_val in [0u64, 7, 1024] {
        let args = [EvalValue::Scalar(0x1000), EvalValue::Scalar(0x2000), EvalValue::Scalar(n_val)];
        let got = eval_function_with_memory(&opt, &args, &HashMap::default(), &mut Memory::new()).unwrap().value;
        assert_eq!(got, EvalValue::Scalar(4 + n_val + n_val));
    }
}

#[test]
fn slice_sroa_24b_option_with_fat_ptr_and_storage_live_loop() {
    let mut tys = RecordedTypes::new();
    let u64_ty = tys.intern_int(IntegerWidth::W64, false);
    let u8_ty = tys.intern_int(IntegerWidth::W8, false);
    let bool_ty = tys.intern_bool();
    let unit = tys.intern_unit();
    let ptr_u8 = tys.intern_thin_ptr(u8_ty, Mutability::Mut);
    let slice_pointee = tys.intern(TypeShape::Slice { element: u8_ty }, None);
    let slice_u8 = tys.intern(
        TypeShape::Reference {
            pointee: slice_pointee,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 16, align: 8 }),
    );
    let opt_ty = tys.intern(
        TypeShape::Tuple(vec![u64_ty, slice_u8]),
        Some(SizeAlign { size: 24, align: 8 }),
    );
    let opt_ptr = tys.intern(
        TypeShape::PlaceAddress { pointee: opt_ty },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    let mut orig = Function::new("opt_24b_loop", FunctionAbi::direct(3), u64_ty, tys);
    let p_in = orig.add_param(ptr_u8, ValueFact::NonNull, 0);
    let count = orig.add_param(u64_ty, ValueFact::Unknown, 0);
    let init_acc = orig.add_param(u64_ty, ValueFact::Unknown, 0);
    let [entry, header, some_bb, none_bb, join, body, exit] = std::array::from_fn(|_| orig.new_block());
    let i_param = orig.add_block_param(header, u64_ty);
    let acc_param = orig.add_block_param(header, u64_ty);

    let alias = AliasDomain::local(0);
    let slot = orig.add_slot(StackSlotDecl::new(opt_ty, 24, 8, alias));
    let addr = orig.emit_slot_addr(entry, slot, alias, opt_ptr);
    let c0 = orig.emit_scalar(entry, 0, u64_ty);
    let c1 = orig.emit_scalar(entry, 1, u64_ty);
    let c4 = orig.emit_scalar(entry, 4, u64_ty);
    let ea_entry = orig.push_edge_args(&[c0, init_acc]);
    orig.set_term(entry, Terminator::Goto(JumpTarget::new(header, ea_entry)));

    orig.emit(header, InstRec::new(Opcode::StorageLive, alias, slot.0, 0, 0), unit);
    let has_more = orig.emit_binop(header, BinaryOp::Lt, i_param, count, bool_ty);
    orig.set_term(header, Terminator::branch(has_more, JumpTarget::empty(some_bb), JumpTarget::empty(none_bb)));

    // Some: writes tag=1 at +0 and 16B MakeSlice(p_in, 4) at +8.
    orig.emit_store(some_bb, alias, addr, 0, c1, unit);
    let sl = orig.emit(some_bb, InstRec::new(Opcode::MakeSlice, AliasDomain::NONE, 0, p_in.0, c4.0), slice_u8);
    orig.emit_store(some_bb, alias, addr, 8, sl, unit);
    orig.set_term(some_bb, Terminator::Goto(JumpTarget::empty(join)));

    // None: writes ONLY tag=0 at +0 (bytes +8..24 uninitialized after StorageLive!).
    orig.emit_store(none_bb, alias, addr, 0, c0, unit);
    orig.set_term(none_bb, Terminator::Goto(JumpTarget::empty(join)));

    let tag = orig.emit_load(join, alias, addr, 0, u64_ty);
    let is_some = orig.emit_binop(join, BinaryOp::Ne, tag, c0, bool_ty);
    orig.set_term(join, Terminator::branch(is_some, JumpTarget::empty(body), JumpTarget::empty(exit)));

    // Body: loads 16B slice at +8 and adds its SliceLen (4) to acc.
    let loaded_sl = orig.emit_load(body, alias, addr, 8, slice_u8);
    let sl_len = orig.emit(body, InstRec::new(Opcode::SliceLen, AliasDomain::NONE, 0, loaded_sl.0, 0), u64_ty);
    let next_acc = orig.emit_binop(body, BinaryOp::Add, acc_param, sl_len, u64_ty);
    let next_i = orig.emit_binop(body, BinaryOp::Add, i_param, c1, u64_ty);
    orig.emit(body, InstRec::new(Opcode::StorageDead, alias, slot.0, 0, 0), unit);
    let ea_back = orig.push_edge_args(&[next_i, next_acc]);
    orig.set_term(body, Terminator::Goto(JumpTarget::new(header, ea_back)));

    orig.emit(exit, InstRec::new(Opcode::StorageDead, alias, slot.0, 0, 0), unit);
    orig.set_term(exit, Terminator::Return(Some(acc_param)));
    orig.analyze_cfg_and_escapes();
    orig.recompute_uses();
    verify_function(&orig).unwrap();

    let mut opt = orig.clone();
    promote_local_slots(&mut opt, &mut ForwardStats::default());
    opt.analyze_cfg_and_escapes();
    opt.recompute_uses();
    verify_function(&opt).unwrap();
    assert!(opt.is_slot_retired(slot), "24B Option<(&mut T, &mut [u8])> slot must retire via slice SROA");

    for n in [0u64, 1, 5] {
        let args = [EvalValue::Scalar(0x1000), EvalValue::Scalar(n), EvalValue::Scalar(10)];
        let got = eval_function_with_memory(&opt, &args, &HashMap::default(), &mut Memory::new()).unwrap().value;
        assert_eq!(got, EvalValue::Scalar(10 + 4 * n));
    }
}

#[test]
fn slice_sroa_80b_copy_chain_matches_interpreter_bit_for_bit() {
    let mut tys = RecordedTypes::new();
    let u64_ty = tys.intern_int(IntegerWidth::W64, false);
    let u8_ty = tys.intern_int(IntegerWidth::W8, false);
    let ptr_u8 = tys.intern_thin_ptr(u8_ty, Mutability::Mut);
    let rec_ty = tys.intern(
        TypeShape::Array { element: u64_ty, length: 10 },
        Some(SizeAlign { size: 80, align: 8 }),
    );
    let unit = tys.intern_unit();
    let mut orig = Function::new("copy_80b_diff", FunctionAbi::direct(3), u64_ty, tys);
    let a = orig.add_param(u64_ty, ValueFact::Unknown, 0);
    let b = orig.add_param(u64_ty, ValueFact::Unknown, 0);
    let c = orig.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb = orig.new_block();

    let d0 = AliasDomain::local(0);
    let d1 = AliasDomain::local(1);
    let s0 = orig.add_slot(StackSlotDecl::new(rec_ty, 80, 8, d0));
    let s1 = orig.add_slot(StackSlotDecl::new(rec_ty, 80, 8, d1));
    let p0 = orig.emit_slot_addr(bb, s0, d0, ptr_u8);
    let p1 = orig.emit_slot_addr(bb, s1, d1, ptr_u8);
    for (i, val) in [a, b, c, a, b, c, a, b, c, a].into_iter().enumerate() {
        orig.emit_store(bb, d0, p0, (i as u32) * 8, val, unit);
    }
    let c80 = orig.emit_scalar(bb, 80, u64_ty);
    let (es, el) = orig.push_extra(&[p1.0, p0.0, c80.0]);
    orig.emit(bb, InstRec::new(Opcode::CopyBytes, AliasDomain::NONE, 1, es, el), unit);
    let r0 = orig.emit_load(bb, d1, p1, 0, u64_ty);
    let r1 = orig.emit_load(bb, d1, p1, 40, u64_ty);
    let r2 = orig.emit_load(bb, d1, p1, 72, u64_ty);
    let s_ab = orig.emit_binop(bb, BinaryOp::Add, r0, r1, u64_ty);
    let sum = orig.emit_binop(bb, BinaryOp::Add, s_ab, r2, u64_ty);
    orig.set_term(bb, Terminator::Return(Some(sum)));
    orig.recompute_uses();
    verify_function(&orig).unwrap();

    let mut opt = orig.clone();
    promote_local_slots(&mut opt, &mut ForwardStats::default());
    opt.recompute_uses();
    verify_function(&opt).unwrap();
    assert!(opt.is_slot_retired(s0), "source 80B slot must retire");
    assert!(opt.is_slot_retired(s1), "destination 80B slot must retire");

    for args in [[1u64, 2, 3], [0xdead_beef, 0x1234_5678, 999]] {
        let ev = args.map(EvalValue::Scalar);
        let want = eval_function_with_memory(&orig, &ev, &HashMap::default(), &mut Memory::new()).unwrap().value;
        let got = eval_function_with_memory(&opt, &ev, &HashMap::default(), &mut Memory::new()).unwrap().value;
        assert_eq!(got, want);
    }
}
