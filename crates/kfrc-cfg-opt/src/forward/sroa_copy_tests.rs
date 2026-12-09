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
        sroa_split_slot_copies_and_pairs(&mut f, &mut ForwardStats::default());
        assert_eq!(!f.inst(copy).is_dead(), retain);
        promote_local_slots_once(&mut f, &mut ForwardStats::default());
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
