use super::*;
use kfrc_body::{FunctionAbi, IntegerWidth, Mutability, PassMode, RecordedTypes, SizeAlign};
use kfrc_cfg_ir::eval::{EvalValue, Memory, eval_function_with_memory};
use kfrc_cfg_ir::ir::{ConstData, StackSlotDecl};
use kfrc_cfg_ir::verify::verify_function;

/// Incoming and outgoing raw pointers may be unaligned, and the complete copy
/// is observable including bytes that have no separate field access.
fn copy_through_tagged_slot(bytes: u32, byte_tag: bool, write_fields: bool) -> (Function, ValueId) {
    let mut tys = RecordedTypes::new();
    let byte = tys.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let word = tys.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let tag = if byte_tag { byte } else { word };
    let unit = tys.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let ptr = tys.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Mut,
            pointee: byte,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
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
        FunctionAbi {
            args: vec![PassMode::Direct; 2],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        tag,
        tys,
    );
    let src = f.add_param(ptr, ValueFact::Unknown, 0);
    let dst = f.add_param(ptr, ValueFact::Unknown, 0);
    let bb = f.new_block();
    let alias = AliasDomain::local(0);
    let slot = f.add_slot(StackSlotDecl {
        ty: record,
        size: bytes,
        align: 1,
        alias,
        is_indirect_ret: false,
    });
    let tmp = f.append_inst(
        bb,
        InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
        ptr,
        ValueFact::Unknown,
    );
    let c = f.add_const(ConstData::Scalar(bytes.into()));
    let n = f.append_inst(
        bb,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
        word,
        ValueFact::Const(bytes.into()),
    );
    let copy = |f: &mut Function, d: ValueId, s: ValueId| {
        let (start, len) = f.push_extra(&[d.0, s.0, n.0]);
        f.append_inst(
            bb,
            InstRec::new(Opcode::CopyBytes, AliasDomain::NONE, 1, start, len),
            unit,
            ValueFact::Unknown,
        )
    };
    let first = copy(&mut f, tmp, src);
    if write_fields {
        // Two live word fields plus a byte tag leave less than half the
        // copy unobserved, even though its word fields start at odd offsets.
        for off in [1, 9] {
            f.append_inst(
                bb,
                InstRec::new(Opcode::Store, alias, off, tmp.0, n.0),
                word,
                ValueFact::Unknown,
            );
        }
    }
    let value = f.append_inst(
        bb,
        InstRec::new(Opcode::Load, alias, 0, tmp.0, 0),
        tag,
        ValueFact::Unknown,
    );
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
            let lane = tys.intern(
                TypeShape::Int {
                    width: IntegerWidth::W64,
                    signed: false,
                },
                Some(SizeAlign { size: 8, align: 8 }),
            );
            let reference = tys.intern(
                TypeShape::Reference {
                    mutability: Mutability::Not,
                    pointee: lane,
                },
                Some(SizeAlign { size: 8, align: 8 }),
            );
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
            let unit = tys.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
            let mut f = Function::new(
                "mixed_width",
                FunctionAbi {
                    args: vec![PassMode::Direct; 2],
                    ret: PassMode::Direct,
                    c_variadic: false,
                },
                lane,
                tys,
            );
            let a = f.add_param(reference, ValueFact::NonNull, 0);
            let b = f.add_param(lane, ValueFact::Unknown, 0);
            let bb = f.new_block();
            let alias = AliasDomain::local(0);
            let slot = f.add_slot(StackSlotDecl {
                ty: aggregate,
                size: size as u32,
                align: (size / 2) as u32,
                alias,
                is_indirect_ret: false,
            });
            let addr = f.append_inst(
                bb,
                InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
                ptr,
                ValueFact::Unknown,
            );
            let (start, len) = f.push_extra(&[a.0, b.0]);
            let init = f.append_inst(
                bb,
                InstRec::new(Opcode::MakeAggregate, AliasDomain::NONE, 0, start, len),
                aggregate,
                ValueFact::Unknown,
            );
            f.append_inst(
                bb,
                InstRec::new(Opcode::Store, alias, 0, addr.0, init.0),
                unit,
                ValueFact::Unknown,
            );
            let offset = if read_high { size as u32 / 2 } else { 0 };
            f.append_inst(
                bb,
                InstRec::new(Opcode::Store, alias, size as u32 / 2 - offset, addr.0, a.0),
                unit,
                ValueFact::Unknown,
            );
            let r = f.append_inst(
                bb,
                InstRec::new(Opcode::Load, alias, offset, addr.0, 0),
                lane,
                ValueFact::Unknown,
            );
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
        let write=|f:&mut Function| f.alloc_inst(InstRec::new(Opcode::Store,AliasDomain::local(1),0,addr.0,size.0),f.ty(site),ValueFact::Unknown);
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
                f.alloc_inst(InstRec::new(op,AliasDomain::local(slot),slot,0,0),f.ty(site),ValueFact::Unknown)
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
        let field=f.alloc_inst(InstRec::new(Opcode::FieldAddr,AliasDomain::local(0),off,root.0,0),f.ty(root),ValueFact::Unknown);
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
        let ty = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W128,
                signed,
            },
            Some(SizeAlign {
                size: 16,
                align: 16,
            }),
        );
        let flag = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
        let ptr = types.intern(
            TypeShape::PlaceAddress { pointee: ty },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let unit = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
        let mut f = Function::new(
            "wide_payload",
            FunctionAbi {
                args: vec![PassMode::Direct; 2],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            ty,
            types,
        );
        let cond = f.add_param(flag, ValueFact::Unknown, 0);
        let payload = f.add_param(ty, ValueFact::Unknown, 0);
        let [entry, initialize, join, read, empty] = std::array::from_fn(|_| f.new_block());
        let alias = AliasDomain::local(0);
        let slot = f.add_slot(StackSlotDecl {
            ty,
            size: 16,
            align: 16,
            alias,
            is_indirect_ret: false,
        });
        let addr = f.append_inst(
            entry,
            InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
            ptr,
            ValueFact::Unknown,
        );
        let edge = |block| JumpTarget {
            block,
            args: RangeU32::EMPTY,
        };
        f.set_term(
            entry,
            Terminator::Branch {
                cond,
                then_target: edge(initialize),
                else_target: edge(join),
            },
        );
        f.append_inst(
            initialize,
            InstRec::new(Opcode::Store, alias, 0, addr.0, payload.0),
            unit,
            ValueFact::Unknown,
        );
        f.set_term(initialize, Terminator::Goto(edge(join)));
        f.set_term(
            join,
            Terminator::Branch {
                cond,
                then_target: edge(read),
                else_target: edge(empty),
            },
        );
        let loaded = f.append_inst(
            read,
            InstRec::new(Opcode::Load, alias, 0, addr.0, 0),
            ty,
            ValueFact::Unknown,
        );
        f.set_term(read, Terminator::Return(Some(loaded)));
        let zero = f.add_const(ConstData::Scalar(0));
        let zero = f.append_inst(
            empty,
            InstRec::new(Opcode::Const, AliasDomain::NONE, zero.0, 0, 0),
            ty,
            ValueFact::Unknown,
        );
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
        let unit = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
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
            FunctionAbi {
                args: vec![PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            outer,
            types,
        );
        let input = f.add_param(word, ValueFact::Unknown, 0);
        let [entry, left, right, other, join] = std::array::from_fn(|_| f.new_block());
        let alias = AliasDomain::local(0);
        let slot = f.add_slot(StackSlotDecl {
            ty: outer,
            size: size as u32,
            align: size as u32,
            alias,
            is_indirect_ret: false,
        });
        let addr = f.append_inst(
            entry,
            InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
            ptr,
            ValueFact::Unknown,
        );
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
            f.append_inst(
                b,
                InstRec::new(Opcode::Store, alias, 0, addr.0, v.0),
                unit,
                ValueFact::Unknown,
            );
            f.set_term(b, Terminator::Goto(edge(join)));
        }
        let read = f.append_inst(
            join,
            InstRec::new(Opcode::Load, alias, 0, addr.0, 0),
            outer,
            ValueFact::Unknown,
        );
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
        reset.append_inst(
            other,
            InstRec::new(Opcode::StorageLive, alias, slot.0, 0, 0),
            unit,
            ValueFact::Unknown,
        );
        refuse(reset);
        let mut missing = f;
        let store = missing.blocks[other.index()].insts.pop().unwrap();
        missing.inst_mut(store).mark_dead();
        refuse(missing);
    }
}
