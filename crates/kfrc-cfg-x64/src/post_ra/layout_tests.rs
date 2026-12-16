//! Verify final placement with actual rel8 displacements and machine evaluation.
use super::*;
use crate::mir::CondCode;
fn bb(label: u32, depth: u16, insts: Vec<MInst>) -> MBlock {
    MBlock {
        label,
        loop_depth: depth,
        is_cold: false,
        is_diverging: false,
        insts,
    }
}
fn machine(blocks: Vec<MBlock>) -> MFunc {
    use kfrc_body::{FunctionAbi, PassMode, RecordedTypes, SizeAlign, TypeShape};
    use kfrc_cfg_ir::{
        LirFunction,
        ir::{Function, Terminator},
    };
    let mut types = RecordedTypes::new();
    let ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let mut f = Function::new(
        "placement",
        FunctionAbi {
            args: vec![],
            ret: PassMode::Ignore,
            c_variadic: false,
        },
        ty,
        types,
    );
    let entry = f.new_block();
    f.blocks[entry.index()].term = Terminator::Return(None);
    let mut m = crate::isel::select_instructions(&LirFunction::try_seal(f).unwrap());
    m.rbp_as_gpr = true;
    m.blocks = blocks;
    m
}
fn mov(dst: PReg, imm: i64) -> MInst {
    MInst::MovImm {
        dst: Reg::Phys(dst),
        imm,
    }
}

#[test]
fn allocator_does_not_invent_a_successor_after_a_diverging_call() {
    for diverges in [true, false] {
        let mut call = bb(
            0,
            0,
            vec![MInst::CallDirect {
                symbol: "effect".into(),
                args: vec![],
                stack_args: vec![],
                ret: None,
                ret2: None,
                xmm_args: vec![],
                xmm_rets: vec![],
                has_wide_vec_arg: false,
                varargs_al: None,
                preserve_most: false,
                extra_rets: vec![],
            }],
        );
        call.is_diverging = diverges;
        let mut m = machine(vec![call, bb(1, 0, vec![MInst::Trap])]);
        m.has_calls = true;
        crate::ra_bridge::allocate_registers_wimmer(&mut m).unwrap();
        let mut code = m.blocks.iter().flat_map(|b| &b.insts);
        assert!(code.clone().any(|i| matches!(i, MInst::CallDirect { .. })));
        assert_eq!(code.any(|i| matches!(i, MInst::Trap)), !diverges);
    }
}
fn ret() -> MInst {
    MInst::Ret {
        ret_regs: vec![PReg::Rax],
        ret_xmms: vec![],
    }
}
fn j(t: u32) -> MInst {
    MInst::Jmp { target: t }
}
fn je(t: u32) -> MInst {
    MInst::Jcc {
        cc: CondCode::E,
        target: t,
    }
}
fn cmp() -> MInst {
    MInst::CmpRI {
        lhs: Reg::Phys(PReg::Rdi),
        imm: 0,
        is_32: false,
    }
}

#[test]
fn split_fallthrough_skips_the_trampoline_after_allocation() {
    let mut m = machine(vec![
        bb(0, 0, vec![cmp(), je(1)]),
        bb(10, 0, vec![j(2)]),
        bb(1, 0, vec![mov(PReg::Rax, 22), ret()]),
        bb(2, 0, vec![mov(PReg::Rax, 33), ret()]),
    ]);
    super::post_alloc_cfg_cleanup(&mut m);
    assert!(m.blocks.iter().all(|b| b.label != 10));
    assert!(matches!(
        m.blocks[0].insts.as_slice(),
        [MInst::CmpRI { .. }, MInst::Jcc { cc: CondCode::Ne, target: 2 }, ..]
    ));
    for (input, expected) in [(0, 22), (1, 33)] {
        assert_eq!(crate::eval::eval_machine(&m, &[input]).unwrap().0, expected);
    }
}

#[test]
fn placed_diamond_preserves_both_edges_and_live_flags() {
    let mut m = machine(vec![
        bb(9, 0, vec![cmp(), je(8)]),
        bb(7, 0, vec![mov(PReg::Rax, 12), j(5)]),
        bb(8, 0, vec![mov(PReg::Rax, 19)]),
        bb(5, 0, vec![ret()]),
    ]);
    m.blocks[1].is_cold = true;
    super::layout::place(&mut m.blocks);
    assert_eq!(
        m.blocks.iter().map(|b| b.label).collect::<Vec<_>>(),
        [9, 8, 5, 7]
    );
    for (input, expected) in [(0, 19), (1, 12)] {
        assert_eq!(crate::eval::eval_machine(&m, &[input]).unwrap().0, expected);
    }
}
#[test]
fn edge_copy_cannot_clobber_the_other_path() {
    for (alternate, hoisted) in [
        (mov(PReg::Rax, 7), true),
        (
            MInst::Mov {
                dst: Reg::Phys(PReg::Rcx),
                src: Reg::Phys(PReg::Rax),
            },
            false,
        ),
    ] {
        let mut b = vec![
            bb(0, 0, vec![cmp(), je(2)]),
            bb(1, 0, vec![alternate, ret()]),
            bb(2, 0, vec![mov(PReg::Rax, 0), j(3)]),
            bb(3, 0, vec![ret()]),
        ];
        super::edge_hoist::run(&mut b, None, (0, 0));
        assert_eq!(b[2].insts.len() == 1, hoisted);
        assert_eq!(b[0].insts.len() == 3, hoisted);
    }
}

#[test]
fn entry_alignment_distinguishes_vector_work_from_register_moves() {
    use crate::mir::XmmOperand;
    use kfrc_body::{CodeSectionTier, Simd128Op};
    let encode = |m: &MFunc| crate::encode::encode_with_alignment(m, 16, 32).align;
    let xmm = XmmOperand::phys(1);
    let mut m = machine(vec![bb(0, 1, vec![MInst::ZeroXmm { dst: xmm }, ret()])]);
    m.section_tier = CodeSectionTier::Hot;
    assert_eq!(encode(&m), 16);
    m.blocks[0].insts[0] = MInst::Simd128Xmm {
        op: Simd128Op::BitXor,
        dst: xmm,
        lhs: xmm,
        rhs: XmmOperand::phys(2),
        bitmask_dst: None,
        tmp1: None,
        tmp2: None,
        aux_xmm0: None,
    };
    assert_eq!(encode(&m), 32);
    m.blocks[0].is_cold = true;
    assert_eq!(encode(&m), 1);
    m.blocks[0].is_cold = false;
    m.section_tier = CodeSectionTier::Cold;
    assert_eq!(encode(&m), 1);
    m.blocks[0].insts[0] = MInst::LeaTable {
        dst: Reg::Phys(PReg::Rax),
        align: 8,
        data: vec![0; 8].into(),
    };
    assert_eq!(encode(&m), 8);
}

#[test]
fn loop_padding_relaxes_tight_short_branch_to_align_hot_loop() {
    // 2-byte entry jump, 5-byte mov, 2-byte loop back edge. 120 bytes
    // before the return leave the initial entry branch exactly at +127.
    // Reliable loop alignment relaxes `je 3` to `0F 84 rel32` so the hot
    // loop header still lands on a 32-byte boundary with an exact target.
    let make = |fill: usize, align| {
        let mut b = vec![
            bb(0, 0, vec![je(3)]),
            bb(1, 1, vec![mov(PReg::Rax, 0x12345678), je(1)]),
            bb(2, 0, (0..fill).map(|_| MInst::Trap).collect()),
            bb(3, 0, vec![ret()]),
        ];
        // >200 blocks without changing any actual PC offsets.
        b.extend((4..206).map(|label| bb(label, 0, vec![])));
        crate::encode::encode_with_alignment(&machine(b), align, 32).bytes
    };
    let find_mov = |code: &[u8]| {
        code.windows(5)
            .position(|x| x == [0xb8, 0x78, 0x56, 0x34, 0x12])
            .unwrap()
    };
    assert_eq!(find_mov(&make(0, 16)), 16);
    let roomy = make(0, 32);
    assert_eq!(find_mov(&roomy), 32);
    let tight = make(60, 32); // ud2 is two bytes.
    assert_eq!(&tight[..2], &[0x0F, 0x84]);
    assert_eq!(find_mov(&tight), 32);
    let rel32 = i32::from_le_bytes(tight[2..6].try_into().unwrap());
    let target = (6isize + rel32 as isize) as usize;
    assert_eq!(tight[target], 0xC3, "relaxed je must land exactly on ret");
}

#[test]
fn backedge_padding_respects_the_exclusive_end_and_known_entry_phase() {
    let reg = Reg::Phys(PReg::Rdi);
    let encode = |count, tail: Vec<MInst>, alignment| {
        let mut body = vec![mov(PReg::Rax, 0x12345678); count];
        body.extend(tail);
        body.push(je(1));
        let m = machine(vec![bb(0, 0, vec![j(1)]), bb(1, 1, body), bb(2, 0, vec![ret()])]);
        let code = crate::encode::encode_with_alignment(&m, alignment, alignment).bytes;
        let header = 2 + usize::from(code[1]);
        assert_eq!(code[header], 0xb8);
        let end = code.len() - 1;
        assert_eq!(code[end - 2], 0x74);
        assert_eq!(end - usize::from(code[end - 1].wrapping_neg()), header);
        (header, end)
    };
    // 30 bytes fit, but a 32-byte loop ends exactly at the next boundary.
    assert_eq!(encode(5, vec![cmp()], 32), (32, 62));
    assert_eq!(encode(5, vec![mov(PReg::Rax, 0), cmp()], 32), (16, 48));
    let add = MInst::AddCarryImm { dst: reg, lhs: reg, imm: 3 };
    let tail = vec![mov(PReg::Rax, 0), add];
    // 48 bytes: the minimum 16-byte padding phase would end at 64.
    assert_eq!(encode(8, tail.clone(), 32), (32, 80));
    assert_eq!(encode(8, tail, 16), (16, 64));
    // A fused TEST/Jcc pair, but not the Jcc alone, straddles 64.
    assert_eq!(encode(9, vec![cmp()], 32), (32, 82));
    assert_eq!(encode(9, vec![cmp()], 16), (16, 66));
}

#[test]
fn preheader_branch_skips_padding_and_preserves_loop_alignment() {
    let blocks = vec![
        bb(0, 0, vec![j(1)]),
        bb(1, 0, vec![mov(PReg::Rax, 0x12345678)]),
        bb(2, 1, vec![cmp(), je(2)]),
        bb(3, 0, vec![ret()]),
    ];
    let bytes = crate::encode::encode_with_alignment(&machine(blocks), 32, 32).bytes;
    let entry = 2 + usize::from(bytes[1]);
    assert_eq!(&bytes[entry..entry + 5], &[0xb8, 0x78, 0x56, 0x34, 0x12]);
    assert_eq!(entry + 5, 32);
}

#[test]
fn backward_join_inside_loop_does_not_get_header_padding() {
    // Both arms feed block 2. The layout puts 3 after 2 so its jump goes
    // backwards, but the only cycle goes through block 1.
    let blocks = vec![
        bb(0, 0, vec![j(1)]),
        bb(1, 1, vec![cmp(), je(3), j(2)]),
        bb(2, 1, vec![mov(PReg::Rax, 0x12345678), j(1)]),
        bb(3, 1, vec![mov(PReg::Rax, 0x76543210), j(2)]),
    ];
    let bytes = crate::encode::encode_x86_64(&machine(blocks)).bytes;
    let join = bytes.windows(5)
        .position(|x| x == [0xb8, 0x78, 0x56, 0x34, 0x12])
        .unwrap();
    assert_eq!(&bytes[join - 2..join], &[0xeb, 0x00]);
    let header = join + 7 - usize::from(bytes[join + 6].wrapping_neg());
    assert_eq!(header % 16, 0);
    assert!(join - header < 16);
}

#[test]
fn shift_split_backward_join_only_when_both_windows_improve() {
    let encode = |count| {
        let mut entry = vec![mov(PReg::Rax, 1); 5];
        entry.extend([mov(PReg::Rax, 0), mov(PReg::Rax, 0), j(2)]);
        let mut body = vec![mov(PReg::Rax, 42); count];
        body.push(j(2));
        crate::encode::encode_with_alignment(&machine(vec![
            bb(0, 0, entry),
            bb(1, 1, body),
            bb(2, 1, vec![cmp(), je(1)]),
            bb(3, 0, vec![ret()]),
        ]), 32, 32)
        .bytes
    };
    // Entry jumps over the pad. The target at 31 and CMP/Jcc at 63
    // now start at 32 and 64, and both displacements account for the NOP.
    let bytes = encode(6);
    assert_eq!(&bytes[29..33], &[0xeb, 33, 0x90, 0xb8]);
    assert_eq!(&bytes[64..69], &[0x48, 0x85, 0xff, 0x74, 0xdb]);
    assert_eq!(encode(5)[31], 0xb8);
}

#[test]
fn edge_hoist_preserves_cmp_jcc_macro_fusion() {
    // When `cmp` does not read hoisted `dest`, hoisted copy lands BEFORE `cmp`,
    // keeping `cmp + jcc` adjacent for macro-fusion.
    let mut b = vec![
        bb(0, 0, vec![cmp(), je(2)]),
        bb(1, 0, vec![mov(PReg::Rax, 7), ret()]),
        bb(2, 0, vec![mov(PReg::Rax, 0), j(3)]),
        bb(3, 0, vec![ret()]),
    ];
    super::edge_hoist::run(&mut b, None, (0, 0));
    assert!(matches!(
        b[0].insts.as_slice(),
        [MInst::MovImm { .. }, MInst::CmpRI { .. }, MInst::Jcc { .. }]
    ));

    // When `cmp` DOES read hoisted `dest` (`rdi`), skip hoisting rather than
    // splicing between `cmp` and `jcc` and breaking macro-fusion.
    let mut conflict = vec![
        bb(0, 0, vec![cmp(), je(2)]),
        bb(1, 0, vec![mov(PReg::Rdi, 7), ret()]),
        bb(2, 0, vec![mov(PReg::Rdi, 0), j(3)]),
        bb(3, 0, vec![ret()]),
    ];
    super::edge_hoist::run(&mut conflict, None, (0, 0));
    assert!(matches!(
        conflict[0].insts.as_slice(),
        [MInst::CmpRI { .. }, MInst::Jcc { .. }]
    ));
    assert_eq!(conflict[2].insts.len(), 2);
}

#[test]
fn edge_hoist_allows_rbp_when_rsp_framed_and_protects_frame_reg() {
    let mk = || {
        vec![
            bb(0, 0, vec![cmp(), je(2)]),
            bb(1, 0, vec![mov(PReg::Rbp, 7), ret()]),
            bb(2, 0, vec![mov(PReg::Rbp, 0), j(3)]),
            bb(3, 0, vec![ret()]),
        ]
    };
    let mut rsp_framed = mk();
    super::edge_hoist::run(&mut rsp_framed, Some(PReg::Rsp), (0, 0));
    assert_eq!(
        rsp_framed[0].insts.len(),
        3,
        "Rbp is an ordinary GPR when frame is Rsp"
    );

    let mut rbp_framed = mk();
    super::edge_hoist::run(&mut rbp_framed, Some(PReg::Rbp), (0, 0));
    assert_eq!(
        rbp_framed[0].insts.len(),
        2,
        "Rbp must never be hoisted when frame is Rbp"
    );
}

#[test]
fn hot_returns_keep_inline_epilogue_while_cold_returns_share() {
    let mut m = machine(vec![
        bb(0, 0, vec![mov(PReg::Rbx, 3), cmp(), je(1)]),
        bb(1, 0, vec![mov(PReg::Rax, 1), ret()]),
        bb(2, 0, vec![mov(PReg::Rax, 2), ret()]),
    ]);
    m.rbp_as_gpr = false;
    m.total_frame_bytes = 16;
    m.used_callee_saved = vec![PReg::Rbx, PReg::R12, PReg::R13];
    let bytes = crate::encode::encode_x86_64(&m).bytes;
    let ret_count = bytes.iter().filter(|&&b| b == 0xC3).count();
    assert_eq!(ret_count, 2, "two hot returns must emit inline epilogues");

    // Mark both returns cold: cold returns share one epilogue via jmp.
    m.blocks[1].is_cold = true;
    m.blocks[2].is_cold = true;
    let cold_bytes = crate::encode::encode_x86_64(&m).bytes;
    let cold_rets = cold_bytes.iter().filter(|&&b| b == 0xC3).count();
    assert_eq!(cold_rets, 1, "two cold returns should share one epilogue");
}

#[test]
fn ext_tsp_layout_prefers_non_call_loop_continuation_over_ret_arm() {
    // Same loop depth on both arms: block 2 continues the loop (no call/ret),
    // while block 1 returns early. Ext-TSP should fall through 0 -> 2 rather than 0 -> 1.
    let mut m = machine(vec![
        bb(0, 1, vec![cmp(), je(2)]),
        bb(1, 1, vec![mov(PReg::Rax, 99), ret()]),
        bb(2, 1, vec![mov(PReg::Rax, 1), j(0)]),
    ]);
    super::layout::place(&mut m.blocks);
    assert_eq!(
        m.blocks.iter().map(|b| b.label).collect::<Vec<_>>(),
        [0, 2, 1]
    );
    assert_eq!(crate::eval::eval_machine(&m, &[1]).unwrap().0, 99);
}

#[test]
fn byte_compare_encodes_low_registers_and_rex_for_unsigned_conditions() {
    use crate::encode::encode_x86_64;
    for (r, cc, expected) in [
        (PReg::Rax, CondCode::E, &[0x3c, 0xff][..]),
        (PReg::Rcx, CondCode::Ne, &[0x80, 0xf9, 0xff]),
        (PReg::Rsi, CondCode::B, &[0x40, 0x80, 0xfe, 0xff]),
        (PReg::R12, CondCode::Ae, &[0x41, 0x80, 0xfc, 0xff]),
    ] {
        let dst = Reg::Phys(r);
        let m = machine(vec![bb(
            0,
            0,
            vec![
                MInst::Load {
                    dst,
                    mem: MemOp::base_disp(Reg::Phys(PReg::Rdi), 0),
                    bytes: 1,
                },
                MInst::CmpRI {
                    lhs: dst,
                    imm: 255,
                    is_32: true,
                },
                MInst::SetCc {
                    cc,
                    dst: Reg::Phys(PReg::Rax),
                },
                ret(),
            ],
        )]);
        let code = encode_x86_64(&m).bytes;
        assert!(
            code.windows(expected.len()).any(|w| w == expected),
            "{code:02x?}"
        );
    }
}

#[test]
fn byte_compare_requires_a_fresh_byte_and_dead_signed_flags_on_both_edges() {
    use crate::encode::encode_x86_64;
    let cmp = MInst::CmpRI {
        lhs: Reg::Phys(PReg::Rdi),
        imm: 255,
        is_32: true,
    };
    let signed = MInst::SetCc {
        cc: CondCode::L,
        dst: Reg::Phys(PReg::Rax),
    };
    let expect_wide = |m: MFunc| {
        let code = encode_x86_64(&m).bytes;
        assert!(
            code.windows(6).any(|w| w == [0x81, 0xff, 0xff, 0, 0, 0]),
            "{code:02x?}"
        );
    };
    expect_wide(machine(vec![bb(
        0,
        0,
        vec![mov(PReg::Rdi, 42), cmp.clone(), signed.clone(), ret()],
    )]));
    expect_wide(machine(vec![bb(
        0,
        0,
        vec![
            mov(PReg::Rdi, 42),
            mov(PReg::Rdi, 511),
            cmp.clone(),
            MInst::SetCc {
                cc: CondCode::E,
                dst: Reg::Phys(PReg::Rax),
            },
            ret(),
        ],
    )]));
    // Both outcomes pass the same flags through the branch. In particular,
    // Jcc; Jmp must not hide the taken edge from the liveness check.
    for target in [1, 2] {
        let split = MInst::Jcc {
            cc: CondCode::Ne,
            target,
        };
        expect_wide(machine(vec![
            bb(
                0,
                0,
                vec![mov(PReg::Rdi, 42), cmp.clone(), split, j(3 - target)],
            ),
            bb(1, 0, vec![signed.clone(), ret()]),
            bb(2, 0, vec![mov(PReg::Rax, 99), ret()]),
        ]));
    }
}

#[test]
fn narrow_comparisons_only_when_all_consumers_agree() {
    let [x, y, tmp, result] = [PReg::Rdi, PReg::Rsi, PReg::Rcx, PReg::Rax].map(Reg::Phys);
    for compare in [cmp(), MInst::CmpRR { lhs: x, rhs: y, is_32: false }] {
        for cc in [CondCode::L, CondCode::Ge, CondCode::E, CondCode::A] {
            for value in [0, 1, 0x7fff_ffff, 0x8000_0000, 0xffff_ffff] {
                let mut seq = vec![
                    mov(PReg::Rdi, value),
                    mov(PReg::Rsi, 0),
                    compare.clone(),
                    MInst::SetCc { dst: tmp, cc: CondCode::Ne },
                    MInst::Mov { dst: y, src: tmp },
                    MInst::SetCc { dst: result, cc },
                    ret(),
                ];
                let eval = |seq| crate::eval::eval_machine(&machine(vec![bb(0, 0, seq)]), &[]).unwrap().0;
                let expected = eval(seq.clone());
                peephole_phys_block(&mut seq, false, None, (0, 0), false);
                let narrowed = seq.iter().any(|i| matches!(
                    i, MInst::CmpRI { is_32: true, .. } | MInst::CmpRR { is_32: true, .. }
                ));
                assert_eq!(narrowed, matches!(cc, CondCode::E | CondCode::A));
                assert_eq!(eval(seq), expected, "{compare:?}, {cc:?}, {value:#x}");
            }
        }
    }
}

#[test]
fn an_unsigned_branch_can_pass_signed_flags_through_an_edge_block() {
    for cc in [CondCode::E, CondCode::Ne] {
        let mut m = machine(vec![
            bb(0, 0, vec![mov(PReg::Rdi, 0x8000_0000), cmp(), MInst::Jcc { cc, target: 2 }]),
            bb(1, 0, vec![mov(PReg::Rax, 27), ret()]),
            bb(2, 0, vec![mov(PReg::Rcx, 3), j(3)]),
            bb(3, 0, vec![MInst::SetCc { dst: Reg::Phys(PReg::Rax), cc: CondCode::L }, ret()]),
        ]);
        let expected = crate::eval::eval_machine(&m, &[]).unwrap().0;
        crate::ra_bridge::allocate_registers_wimmer(&mut m).unwrap();
        assert_eq!(crate::eval::eval_machine(&m, &[]).unwrap().0, expected);
    }
}

#[test]
fn setcc_zero_first_respects_comparison_operands_and_rex() {
    let emit = |compare, dst| {
        let set = MInst::SetCc {
            dst: Reg::Phys(dst),
            cc: CondCode::Ne,
        };
        crate::encode::encode_x86_64(&machine(vec![bb(0, 0, vec![compare, set, ret()])])).bytes
    };
    assert_eq!(
        emit(cmp(), PReg::R9),
        [
            0x45, 0x31, 0xc9, 0x48, 0x85, 0xff, 0x41, 0x0f, 0x95, 0xc1, 0xc3
        ]
    );
    // The old destination supplies a value or part of an address. It must
    // survive the compare; MOVZX can only be removed on the independent path.
    let mut mem = MemOp::base_disp(Reg::Phys(PReg::Rdi), 0);
    mem.index = Some((Reg::Phys(PReg::Rsi), 2));
    let test = MInst::TestMI {
        mem,
        bytes: 1,
        imm: 1,
    };
    for (compare, dst) in [
        (cmp(), PReg::Rdi),
        (test.clone(), PReg::Rdi),
        (test, PReg::Rsi),
    ] {
        assert!(
            emit(compare, dst)
                .windows(3)
                .any(|b| b == [0x40, 0x0f, 0xb6])
        );
    }
}

#[test]
fn double_shift_reuses_only_an_intact_count() {
    let [ax, cx, di, si] = [PReg::Rax, PReg::Rcx, PReg::Rdi, PReg::Rsi].map(Reg::Phys);
    for result in [ax, cx, di] {
        let copy = MInst::Mov { dst: cx, src: di };
        let mut seq = vec![
            copy.clone(),
            MInst::ShrdCl {
                dst: result,
                lo: si,
                hi: di,
                cnt: cx,
            },
            copy,
            MInst::AluRR {
                op: AluOp::Shr,
                dst: ax,
                lhs: result,
                rhs: cx,
                is_32: false,
            },
            ret(),
        ];
        let before = machine(vec![bb(0, 0, seq.clone())]);
        peephole_phys_block(&mut seq, false, None, (0, 0), false);
        assert_eq!(seq.len(), if result == ax { 4 } else { 5 });
        let after = machine(vec![bb(0, 0, seq)]);
        for cnt in [0, 1, 7, 33, 63, 64, 127, u64::MAX] {
            let eval = |m: &MFunc| crate::eval::eval_machine(m, &[cnt, 0x93fce6b1a7d95]).unwrap().0;
            assert_eq!(eval(&before), eval(&after));
        }
    }
}

#[test]
fn wide_multiply_can_exchange_factors_but_not_read_an_overwritten_source() {
    let [ax, dx, di, si] = [PReg::Rax, PReg::Rdx, PReg::Rdi, PReg::Rsi].map(Reg::Phys);
    for (a, b, src, fold) in [
        (di, si, di, true),
        (dx, ax, si, true),
        (ax, dx, di, true),
        (di, si, dx, false),
        (dx, si, di, false),
    ] {
        for signed in [false, true] {
            let mut seq = vec![
                mov(PReg::Rax, -27),
                mov(PReg::Rdx, 317),
                MInst::AluRR {
                    op: AluOp::Xor,
                    dst: dx,
                    lhs: a,
                    rhs: b,
                    is_32: false,
                },
                MInst::Mov { dst: ax, src },
                MInst::MulWide {
                    dst_lo: ax,
                    dst_hi: dx,
                    lhs: ax,
                    rhs: dx,
                    signed,
                },
                MInst::AluRR {
                    op: AluOp::Xor,
                    dst: ax,
                    lhs: ax,
                    rhs: dx,
                    is_32: false,
                },
                ret(),
            ];
            let before = machine(vec![bb(0, 0, seq.clone())]);
            peephole_phys_block(&mut seq, false, None, (0, 0), false);
            let after = machine(vec![bb(0, 0, seq)]);
            let size = |m: &MFunc| crate::encode::encode_x86_64(m).bytes.len();
            assert_eq!(size(&after) < size(&before), fold);
            for args in [
                [1, 0],
                [u64::MAX, 257],
                [0xabcdef0123456789, 0x8080808080808080],
            ] {
                let eval = |m: &MFunc| crate::eval::eval_machine(m, &args).unwrap().0;
                assert_eq!(eval(&before), eval(&after));
            }
        }
    }
}

#[test]
fn folded_fallthrough_keeps_flags_for_join() {
    let mut m = machine(vec![
        bb(0, 0, vec![cmp(), je(1)]),
        bb(
            1,
            0,
            vec![
                MInst::SetCc {
                    cc: CondCode::E,
                    dst: Reg::Phys(PReg::Rax),
                },
                ret(),
            ],
        ),
    ]);
    super::post_alloc_cfg_cleanup(&mut m);
    for (input, expected) in [(0, 1), (11, 0)] {
        assert_eq!(crate::eval::eval_machine(&m, &[input]).unwrap().0, expected);
    }
}

#[test]
fn a_mask_miss_falls_into_the_scan_step_only_for_the_tested_register() {
    use crate::mir::XmmOperand;
    let scan = Reg::Phys(PReg::Rdi);
    let mask = Reg::Phys(PReg::Rax);
    let xmm = XmmOperand::phys(0);
    for cc in [CondCode::E, CondCode::Ne] {
        for (tester, advance, should_place) in
            [(mask, 32, true), (scan, 32, false), (mask, 0, false)]
        {
            let check = vec![
                MInst::SimdWideXmm {
                    op: kfrc_body::Simd128Op::Bitmask8,
                    dst: xmm,
                    lhs: xmm,
                    rhs: xmm,
                    rhs_mem: None,
                    is_512: false,
                    bitmask_dst: Some(mask),
                    tmp: None,
                },
                MInst::Movsx {
                    dst: mask,
                    src: mask,
                    src_bits: 32,
                },
                MInst::Mov32 {
                    dst: mask,
                    src: mask,
                },
                MInst::CmpRI {
                    lhs: tester,
                    imm: 0,
                    is_32: true,
                },
                MInst::Jcc {
                    cc,
                    target: if cc == CondCode::E { 3 } else { 2 },
                },
                j(if cc == CondCode::E { 2 } else { 3 }),
            ];
            let mut blocks = vec![
                bb(0, 1, vec![cmp(), je(4)]),
                bb(1, 1, check),
                // The hit arm really is a nested verification loop. A
                // plain exit would prefer the scan step even without a mask.
                bb(2, 2, vec![cmp(), je(2), j(0)]),
                bb(
                    3,
                    1,
                    vec![
                        MInst::Lea {
                            dst: scan,
                            mem: MemOp::base_disp(scan, advance),
                        },
                        j(0),
                    ],
                ),
                bb(4, 0, vec![ret()]),
            ];
            super::layout::place(&mut blocks);
            assert_eq!(
                blocks[2].label,
                if should_place { 3 } else { 2 },
                "{cc:?}, {tester:?}, advance={advance}"
            );
        }
    }
}

#[test]
fn split_latch_runs_directly_unless_its_label_is_shared() {
    let n = Reg::Phys(PReg::Rdi);
    let mut m = machine(vec![
        bb(0, 0, vec![cmp(), je(3)]),
        bb(
            1,
            1,
            vec![
                MInst::AluRI {
                    op: AluOp::Sub,
                    dst: n,
                    lhs: n,
                    imm: 1,
                    is_32: false,
                },
                cmp(),
                je(3),
            ],
        ),
        bb(9, 1, vec![j(1)]),
        bb(
            3,
            0,
            vec![
                MInst::SetCc {
                    dst: Reg::Phys(PReg::Rax),
                    cc: CondCode::E,
                },
                ret(),
            ],
        ),
    ]);
    let orig = m.clone();
    super::layout::fold_split_latches(&mut m.blocks);
    assert_eq!(m.blocks.len(), 3);
    assert!(matches!(
        m.blocks[1].insts.last(),
        Some(MInst::Jcc {
            cc: CondCode::Ne,
            target: 1
        })
    ));
    for arg in [0, 1, 2, 23, 499] {
        let (value, steps) = crate::eval::eval_machine(&m, &[arg]).unwrap();
        let (reference, original_steps) = crate::eval::eval_machine(&orig, &[arg]).unwrap();
        // The exit consumes the comparison flags, and each taken backedge
        // should execute exactly one fewer machine instruction.
        assert_eq!((value, reference), (1, 1));
        assert_eq!(original_steps - steps, arg.saturating_sub(1));
    }
    for incoming in [
        j(9),
        je(9),
        MInst::JumpTable {
            idx: n,
            tmp: Reg::Phys(PReg::R11),
            targets: vec![3, 9],
        },
    ] {
        let mut shared = orig.blocks.clone();
        shared[0].insts[1] = incoming;
        super::layout::fold_split_latches(&mut shared);
        assert_eq!(shared.len(), 4);
    }
}

#[test]
fn a_split_exit_keeps_its_destination_and_flags() {
    let n = Reg::Phys(PReg::Rdi);
    let result = Reg::Phys(PReg::Rax);
    let orig = machine(vec![
        bb(0, 0, vec![j(1)]),
        bb(1, 1, vec![cmp(), je(3)]),
        bb(9, 1, vec![j(8)]),
        bb(3, 0, vec![mov(PReg::Rax, 7), ret()]),
        bb(
            8,
            0,
            vec![
                MInst::SetCc {
                    dst: result,
                    cc: CondCode::Ne,
                },
                ret(),
            ],
        ),
    ]);
    let mut m = orig.clone();
    super::layout::fold_split_latches(&mut m.blocks);
    assert_eq!(m.blocks.len(), 4);
    assert!(matches!(
        m.blocks[1].insts.last(),
        Some(MInst::Jcc {
            cc: CondCode::Ne,
            target: 8
        })
    ));
    for arg in [0, 1, 999, u64::MAX] {
        let (value, steps) = crate::eval::eval_machine(&m, &[arg]).unwrap();
        let (old, before) = crate::eval::eval_machine(&orig, &[arg]).unwrap();
        assert_eq!(value, old);
        assert_eq!(value, if arg == 0 { 7 } else { 1 });
        assert_eq!(before - steps, if arg == 0 { 0 } else { 1 });
    }
    for incoming in [
        j(9),
        je(9),
        MInst::JumpTable {
            idx: n,
            tmp: Reg::Phys(PReg::R11),
            targets: vec![1, 9],
        },
    ] {
        let mut blocks = orig.blocks.clone();
        blocks[0].insts[0] = incoming;
        super::layout::fold_split_latches(&mut blocks);
        assert_eq!(blocks.len(), 5);
    }
    let mut blocks = orig.blocks;
    blocks[2].insts[0] = j(9);
    super::layout::fold_split_latches(&mut blocks);
    assert_eq!(blocks.len(), 5);
}

#[test]
fn a_backward_join_is_not_a_loop_latch_and_a_forward_latch_is() {
    let blocks = [
        bb(0, 0, vec![j(10)]),
        bb(20, 1, vec![cmp(), je(10), j(40)]),
        bb(10, 1, vec![cmp(), je(20), j(30)]),
        bb(30, 1, vec![j(20)]),
        bb(40, 0, vec![ret()]),
    ];
    let labels = blocks
        .iter()
        .enumerate()
        .map(|(i, b)| (b.label, i))
        .collect();
    let edges = crate::flow::physical_successors(&blocks, &labels);
    let tree = crate::flow::compute_idom(&crate::flow::predecessors(&edges), &edges);
    assert!(tree.dominates(2, 1));
    assert!(!tree.dominates(1, 3));
}

#[test]
fn natural_loops_count_headers_once_and_ignore_unreachable_predecessors() {
    // Outer 1 has latches 3 and 4. Inner 2 has a self-edge.
    // 5 is dead, and 6/7 form a two-entry irreducible cycle.
    let edges = [
        vec![1, 6, 7, 6],
        vec![2, 4],
        vec![2, 3],
        vec![1],
        vec![1],
        vec![3],
        vec![7],
        vec![6],
    ];
    let preds = crate::flow::predecessors(&edges);
    assert_eq!(preds[6], [0, 7]);
    let tree = crate::flow::compute_idom(&preds, &edges);
    assert_eq!(tree.loop_depths(&preds), [0, 1, 2, 1, 1, 0, 0, 0]);
}

#[test]
fn shared_unconditional_step_falls_into_the_loop_header() {
    let input = Reg::Phys(PReg::Rdi);
    let dec = MInst::AluRI {
        op: AluOp::Sub, dst: input, lhs: input, imm: 1, is_32: false,
    };
    let mut blocks = vec![
        bb(0, 0, vec![j(1)]),
        bb(1, 1, vec![MInst::CmpRI { lhs: input, imm: 1, is_32: false }, je(4), j(2)]),
        bb(2, 1, vec![cmp(), je(3), j(4)]),
        bb(3, 0, vec![MInst::Mov { dst: Reg::Phys(PReg::Rax), src: input }, ret()]),
        bb(4, 1, vec![dec, j(1)]),
    ];
    super::layout::place(&mut blocks);
    let labels: Vec<_> = blocks.iter().map(|b| b.label).collect();
    assert!(labels.windows(2).any(|w| w == [4, 1]), "{labels:?}");
    let m = machine(blocks);
    for n in [0, 1, 2, 17] {
        assert_eq!(crate::eval::eval_machine(&m, &[n]).unwrap().0, 0);
    }
}

#[test]
fn scattered_loop_keeps_its_exits_and_falls_through_in_execution_order() {
    let n = Reg::Phys(PReg::Rdi);
    let step = || MInst::AluRI {
        op: AluOp::Sub,
        dst: n,
        lhs: n,
        imm: 1,
        is_32: false,
    };
    let lookup = || MInst::Load {
        dst: Reg::Phys(PReg::Rcx),
        mem: crate::mir::MemOp {
            base: Reg::Phys(PReg::Rsp),
            index: Some((n, 1)),
            disp: -128,
        },
        bytes: 1,
    };
    // Two implicit exits. Half the loop precedes its header in physical
    // order, so the first hop to label 20 is not the backedge.
    let m = machine(vec![
        bb(0, 0, vec![j(10)]),
        bb(
            20,
            2,
            vec![
                lookup(),
                step(),
                cmp(),
                MInst::Jcc {
                    cc: CondCode::Ne,
                    target: 30,
                },
            ],
        ),
        // The exit edge inherits the same depth; the copied result is
        // live and must still reach the common epilogue.
        bb(21, 2, vec![mov(PReg::Rax, 1), j(40)]),
        bb(
            10,
            2,
            vec![
                lookup(),
                cmp(),
                MInst::Jcc {
                    cc: CondCode::Ne,
                    target: 20,
                },
            ],
        ),
        bb(11, 1, vec![mov(PReg::Rax, 0), ret()]),
        bb(30, 2, vec![step(), j(10)]),
        bb(40, 1, vec![ret()]),
    ]);
    for indexed in [false, true] {
        let mut m = m.clone();
        if !indexed {
            for b in &mut m.blocks {
                b.insts.retain(|i| !matches!(i, MInst::Load { .. }));
            }
        }
        let original = m.clone();
        super::layout::place(&mut m.blocks);
        let order: Vec<_> = m.blocks.iter().map(|b| b.label).collect();
        assert!(order.windows(3).any(|w| w == [10, 20, 30]), "{order:?}");
        assert_eq!(order[0], 0);
        for arg in 0..=127 {
            let old = crate::eval::eval_machine(&original, &[arg]).unwrap().0;
            assert_eq!(old, arg % 2);
            assert_eq!(crate::eval::eval_machine(&m, &[arg]).unwrap().0, old);
        }
    }
}

#[test]
fn bypass_only_the_inverse_full_width_return_edge() {
    let [a, b] = [PReg::Rax, PReg::Rdi].map(Reg::Phys);
    let mut m = machine(vec![
        bb(0, 0, vec![mov(PReg::Rax, -17), cmp(), je(2)]),
        bb(1, 0, vec![MInst::Mov { dst: b, src: a }]),
        bb(2, 0, vec![MInst::Mov { dst: a, src: b }, ret()]),
    ]);
    m.total_frame_bytes = 32;
    m.rbp_as_gpr = false;
    let mut optimized = m.clone();
    super::post_alloc_cfg_cleanup(&mut optimized);
    for input in [0, 1, u64::MAX] {
        let expected = if input == 0 { 0 } else { (-17i64) as u64 };
        for f in [&m, &optimized] {
            assert_eq!(crate::eval::eval_machine(f, &[input]).unwrap().0, expected);
        }
    }
    assert_eq!(
        optimized
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter(|i| matches!(i, MInst::Ret { .. }))
            .count(),
        2
    );
    for case in 0..5 {
        let mut g = m.clone();
        match case {
            0 => g.blocks[1].insts[0] = MInst::Mov32 { dst: b, src: a },
            1 => g.blocks[2].insts[0] = MInst::Mov32 { dst: a, src: b },
            2 => {
                g.blocks[2].insts[1] = MInst::Ret {
                    ret_regs: vec![PReg::Rax, PReg::Rdi],
                    ret_xmms: vec![],
                }
            }
            3 => g.rbp_as_gpr = true,
            _ => g.max_local_slot_align = 32,
        }
        super::post_alloc_cfg_cleanup(&mut g);
        assert_eq!(
            g.blocks
                .iter()
                .flat_map(|b| &b.insts)
                .filter(|i| matches!(i, MInst::Ret { .. }))
                .count(),
            1,
            "{case}"
        );
    }
}

#[test]
fn keep_leaf_returns_frameless_and_align_both_diverging_exits() {
    use super::shrink_wrap::diverging::detect;
    let call = || MInst::CallDirect {
        symbol: "abort".into(),
        args: vec![Reg::Phys(PReg::Rdi)],
        stack_args: vec![],
        ret: None,
        ret2: None,
        xmm_args: vec![],
        xmm_rets: vec![],
        has_wide_vec_arg: false,
        varargs_al: None,
        preserve_most: false,
        extra_rets: vec![],
    };
    let slot = MInst::Lea {
        dst: Reg::Phys(PReg::Rdi),
        mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), -8),
    };
    let mut m = machine(vec![
        bb(0, 0, vec![cmp(), je(3)]),
        bb(1, 0, vec![cmp(), je(4)]),
        bb(2, 0, vec![mov(PReg::Rax, 7), ret()]),
        bb(3, 0, vec![call()]),
        bb(4, 0, vec![slot.clone(), call()]),
    ]);
    m.has_calls = true;
    m.rbp_as_gpr = false;
    m.total_frame_bytes = 16;
    for b in &mut m.blocks[3..] {
        b.is_cold = true;
        b.is_diverging = true;
    }
    let code = crate::encode::encode_x86_64(&m);
    let at = |i: usize| code.relocations[i].offset as usize - 1;
    let first = at(0);
    assert_eq!(&code.bytes[first - 2..=first], &[0xc3, 0x50, 0xe8]); // ret; push rax; call
    let next = first + 5;
    assert_eq!(code.bytes[next], 0x55); // push rbp
    assert_eq!(&code.bytes[next + 4..next + 8], &[0x48, 0x83, 0xec, 0x10]);
    assert_eq!(code.bytes[at(1)], 0xe8);
    assert_eq!(crate::eval::eval_machine(&m, &[1]).unwrap().0, 7);

    for case in 0..10 {
        let mut f = m.clone();
        match case {
            0 => f.used_callee_saved.push(PReg::Rbx),
            1 => f.blocks[1].insts.insert(0, slot.clone()),
            2 => f.blocks[3].insts.insert(0, slot.clone()),
            3 => f.blocks[4].insts.insert(0, je(2)),
            4 => f.blocks[4].insts.insert(
                0,
                MInst::SetCc {
                    cc: CondCode::E,
                    dst: Reg::Phys(PReg::Rax),
                },
            ),
            5 => f.blocks[4].is_diverging = false,
            6 => f.outgoing_stack_bytes = 8,
            7 => f.blocks[0].insts.insert(0, call()),
            8 => f.max_local_slot_align = 32,
            _ => f.blocks[3].insts.push(ret()),
        }
        assert!(detect(&f).is_none(), "{case}");
    }
}
