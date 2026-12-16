use kfrc_body::{
    FunctionAbi, IntegerWidth, PassMode, RecordedTypes, Simd128Op, SizeAlign, TypeShape,
};
use kfrc_cfg::codegen::encode::encode_x86_64;
use kfrc_cfg_ir::SirFunction;
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::eval::{EvalValue, eval_function};
use kfrc_cfg_ir::ir::{
    Function, InstRec, Opcode, StackSlotDecl, Terminator, ValueFact, encode_simd_op,
};
use kfrc_cfg_ir::target_features::{SimdLegality, TargetFeatureSet, simd_legality};
use kfrc_cfg_opt::lowering::lower_sir_to_lir;
use kfrc_cfg_x64::eval::eval_machine;
use kfrc_cfg_x64::lower_to_x86_64;
use Simd128Op::*;

const OPS: [(Simd128Op, u8); 9] = [
    (PsadBw, 0xf6),
    (PmaddUbSw, 0x04),
    (PmaddWd, 0xf5),
    (MulLo16, 0xd5),
    (MulHiU16, 0xe4),
    (SatSubU8, 0xd8),
    (SatSubU16, 0xd9),
    (SatSubS8, 0xe8),
    (SatSubS16, 0xe9),
];

#[test]
fn packed_word_and_saturating_ops_require_avx2_for_wide_vectors() {
    use SimdLegality::*;
    for (op, _) in OPS {
        assert_eq!(Simd128Op::from_payload(op.to_payload()), Some(op));
        let mut tf = TargetFeatureSet::baseline();
        if op == PmaddUbSw {
            assert_eq!(simd_legality(op, 128, &tf), Reject);
            assert_eq!(simd_legality(op, 256, &tf), Reject);
            tf.enable("ssse3");
        }
        assert_eq!(simd_legality(op, 128, &tf), Native);
        assert_eq!(simd_legality(op, 256, &tf), SplitToNarrower(128));
        tf.enable("avx");
        assert_eq!(simd_legality(op, 256, &tf), SplitToNarrower(128));
        tf.enable("avx2");
        assert_eq!(simd_legality(op, 256, &tf), Native);
        tf.enable("avx512f");
        assert_eq!(simd_legality(op, 512, &tf), SplitToNarrower(256));
    }
}

// Load [a, b, b, a] and [b, a, a, b] from the same slot, then return the
// requested 64-bit word of the result. This also tests reordering across stores
// and makes both the upper half and the order of noncommutative operands visible.
fn fixture(op: Simd128Op, bytes: u16) -> Function {
    let mut types = RecordedTypes::new();
    let layout = |size| Some(SizeAlign { size, align: size });
    let unit = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let u64_ty = types.intern(
        TypeShape::Int { width: IntegerWidth::W64, signed: false },
        layout(8),
    );
    let u8_ty = types.intern(
        TypeShape::Int { width: IntegerWidth::W8, signed: false },
        layout(1),
    );
    let vec_ty = types.intern(
        TypeShape::Simd { element: u8_ty, lanes: bytes, nominal: None },
        layout(bytes.into()),
    );
    let ptr = types.intern(TypeShape::PlaceAddress { pointee: u64_ty }, layout(8));
    let mut f = Function::new(
        "packed_arithmetic",
        FunctionAbi { args: vec![PassMode::Direct; 3], ret: PassMode::Direct, c_variadic: false },
        u64_ty,
        types,
    );
    if bytes == 32 {
        f.target_features.enable("avx2");
    }
    if op == PmaddUbSw {
        f.target_features.enable("ssse3");
    }
    let a = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let b = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let idx = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb = f.new_block();
    let alias = AliasDomain::local(0);
    let slot = f.add_slot(StackSlotDecl {
        ty: vec_ty, size: bytes.into(), align: bytes.into(), alias, is_indirect_ret: false,
    });
    let mut emit = |opcode, domain, aux, x, y, ty| {
        f.append_inst(bb, InstRec::new(opcode, domain, aux, x, y), ty, ValueFact::Unknown)
    };
    let base = emit(Opcode::SlotAddr, alias, slot.0, 0, 0, ptr);
    let [lhs, rhs] = [[a, b, b, a], [b, a, a, b]].map(|words| {
        for i in 0..bytes / 8 {
            emit(Opcode::Store, alias, u32::from(i) * 8, base.0, words[i as usize].0, unit);
        }
        emit(Opcode::Load, alias, 0, base.0, 0, vec_ty)
    });
    let result = emit(Opcode::VecBinOp, AliasDomain::NONE, encode_simd_op(op), lhs.0, rhs.0, vec_ty);
    emit(Opcode::Store, alias, 0, base.0, result.0, unit);
    let addr = emit(Opcode::IndexAddr, alias, 8, base.0, idx.0, ptr);
    let value = emit(Opcode::Load, alias, 0, addr.0, 0, u64_ty);
    f.set_term(bb, Terminator::Return(Some(value)));
    f.recompute_uses();
    f
}

fn scalar_reference(op: Simd128Op, a: u64, b: u64) -> u64 {
    if op == PsadBw {
        return a.to_le_bytes().into_iter().zip(b.to_le_bytes())
            .map(|(x, y)| (i64::from(x) - i64::from(y)).unsigned_abs())
            .sum();
    }
    let width = match op {
        SatSubU8 | SatSubS8 => 8,
        PmaddWd => 32,
        _ => 16,
    };
    let mask = (1u64 << width) - 1;
    let mut out = 0;
    for shift in (0..64).step_by(width) {
        let x = ((a >> shift) & mask) as i64;
        let y = ((b >> shift) & mask) as i64;
        let lane = match op {
            PmaddUbSw => ((x & 255) * i64::from(y as i8)
                + (x >> 8) * i64::from((y >> 8) as i8)).clamp(-32768, 32767),
            PmaddWd => i64::from(x as i16) * i64::from(y as i16)
                + i64::from((x >> 16) as i16) * i64::from((y >> 16) as i16),
            MulLo16 => x * y,
            MulHiU16 => (x * y) / 65536,
            SatSubU8 | SatSubU16 => (x - y).max(0),
            SatSubS8 => (i64::from(x as i8) - i64::from(y as i8)).clamp(-128, 127),
            SatSubS16 => (i64::from(x as i16) - i64::from(y as i16)).clamp(-32768, 32767),
            _ => unreachable!(),
        };
        out |= (lane as u64 & mask) << shift;
    }
    out
}

// Both VEX forms can encode 256.66.0F.W0. Require a ModRM byte
// and the same map, mandatory prefix and vector length in either form.
fn has_packed_ymm(code: &[u8], opcode: u8) -> bool {
    code.windows(4).any(|w| w[0] == 0xc5 && w[1] & 7 == 5 && w[2] == opcode)
        || code.windows(5).any(|w| {
            w[0] == 0xc4 && w[1] & 31 == 1 && w[2] & 0x87 == 5 && w[3] == opcode
        })
}

#[test]
fn packed_matcher_keeps_map_and_width_constraints_for_both_prefixes() {
    assert!(has_packed_ymm(&[0xc5, 0xfd, 0xd5, 0x04, 0x24], 0xd5));
    assert!(has_packed_ymm(&[0xc4, 0xc1, 0x7d, 0xd5, 0xc0], 0xd5));
    assert!(!has_packed_ymm(&[0xc5, 0xf9, 0xd5, 0xc0], 0xd5));
    assert!(!has_packed_ymm(&[0xc4, 0xc2, 0x7d, 0xd5, 0xc0], 0xd5));
    assert!(!has_packed_ymm(&[0xc4, 0xc1, 0x79, 0xd5, 0xc0], 0xd5));
}

#[test]
fn packed_arithmetic_matches_scalar_lanes_before_and_after_allocation() {
    for (op, opcode) in OPS {
        for bytes in [16, 32] {
            let f = fixture(op, bytes);
            let lir = lower_sir_to_lir(SirFunction::new(f.clone())).unwrap();
            let m = lower_to_x86_64(&lir).mfunc;
            let code = encode_x86_64(&m).bytes;
            let packed = if op == PmaddUbSw {
                // PMADDUBSW uses the 0F 38 map, never a two-byte VEX.
                if bytes == 16 {
                    code.windows(4).any(|w| w[..3] == [0x0f, 0x38, opcode])
                } else {
                    code.windows(5).any(|w| {
                        w[0] == 0xc4 && w[1] & 31 == 2 && w[2] & 0x87 == 5 && w[3] == opcode
                    })
                }
            } else if bytes == 16 {
                code.windows(3).any(|w| w == [0x66, 0x0f, opcode])
                    || code.windows(4).any(|w| w[0] == 0x66 && w[1] & 0xf0 == 0x40
                        && w[2..] == [0x0f, opcode])
            } else {
                has_packed_ymm(&code, opcode)
            };
            assert!(packed, "missing {op:?} at {bytes} bytes: {code:02x?}");
            for (a, b) in [
                (0u64, u64::MAX),
                (u64::MAX, 0x8080_7f7f_807f_0102),
                (0x8000_8000_8000_8000, 0x8000_8000_7fff_7fff),
                (0x8000_7fff_0080_007f, 0x0001_ffff_0001_00ff),
                (0xffff_fffe_8000_1234, 0xffff_00ff_8000_4321),
                (0xfe87_192f_42b0_3380, 0xab3c_a0f0_f20b_ee7f),
            ] {
                for idx in 0..u64::from(bytes / 8) {
                    let args = [a, b, idx];
                    let expected = if idx == 1 || idx == 2 {
                        scalar_reference(op, b, a)
                    } else {
                        scalar_reference(op, a, b)
                    };
                    let ir = eval_function(&f, &args.map(EvalValue::Scalar), &Default::default())
                        .unwrap().value.as_u64().unwrap();
                    let machine = eval_machine(&m, &args).unwrap().0;
                    assert_eq!((ir, machine), (expected, expected), "{op:?}/{bytes} {args:x?}");
                }
            }
        }
    }
}
