use kfrc_body::CodeSectionTier;
use kfrc_cfg_ir::{TargetFeatureSet, ir::CallingConv};
use kfrc_cfg_x64::{
    encode::{encode_x86_64, eval_machine},
    mir::{AluOp, CondCode, MBlock, MFunc, MInst, PReg, Reg},
};

fn leaf(blocks: Vec<Vec<MInst>>) -> MFunc {
    let blocks = blocks
        .into_iter()
        .enumerate()
        .map(|(label, insts)| MBlock {
            label: label as u32,
            loop_depth: 0,
            is_cold: false,
            is_diverging: false,
            insts,
        })
        .collect();
    MFunc {
        symbol: "narrow_mask".into(),
        blocks,
        vreg_count: 0,
        vreg_classes: vec![],
        remat_consts: Default::default(),
        reg_hints: Default::default(),
        entry_bindings: Default::default(),
        entry_bindings_xmm: Default::default(),
        local_frame_bytes: 0,
        used_callee_saved: vec![],
        total_frame_bytes: 0,
        has_calls: false,
        rbp_as_gpr: false,
        target_features: TargetFeatureSet::baseline(),
        func_allows_avx: false,
        ret_is_wide_vec: false,
        max_local_slot_align: 8,
        outgoing_stack_bytes: 0,
        calling_conv: CallingConv::SysV,
        is_nounwind: true,
        section_tier: CodeSectionTier::Normal,
    }
}

fn mask(dst: PReg, src: PReg, imm: i32, is_32: bool) -> MInst {
    MInst::AluRI {
        op: AluOp::And,
        dst: Reg::Phys(dst),
        lhs: Reg::Phys(src),
        imm,
        is_32,
    }
}

fn ret() -> MInst {
    MInst::Ret {
        ret_regs: vec![PReg::Rax],
        ret_xmms: vec![],
    }
}

#[test]
fn dead_flags_allow_a_single_zero_extending_move() {
    use PReg::*;
    let f = leaf(vec![vec![
        mask(Rax, Rax, 0xff, true),
        mask(Rax, Rsp, 0xff, false),
        mask(Rax, Rbp, 0xff, true),
        mask(Rax, Rsi, 0xff, false),
        mask(Rax, Rdi, 0xff, true),
        mask(R8, Rdi, 0xff, false),
        mask(R9, R9, 0xff, true),
        mask(Rax, R8, 0xff, false),
        mask(R10, R11, 0xffff, true),
        mask(Rax, Rdi, 0xffff, false),
        ret(),
    ]]);
    #[rustfmt::skip]
    let expected = [
        0x0f, 0xb6, 0xc0,       // movzx eax, al
        0x40, 0x0f, 0xb6, 0xc4, // movzx eax, spl
        0x40, 0x0f, 0xb6, 0xc5, // movzx eax, bpl
        0x40, 0x0f, 0xb6, 0xc6, // movzx eax, sil
        0x40, 0x0f, 0xb6, 0xc7, // movzx eax, dil
        0x44, 0x0f, 0xb6, 0xc7, // movzx r8d, dil
        0x45, 0x0f, 0xb6, 0xc9, // movzx r9d, r9b
        0x41, 0x0f, 0xb6, 0xc0, // movzx eax, r8b
        0x45, 0x0f, 0xb7, 0xd3, // movzx r10d, r11w
        0x0f, 0xb7, 0xc7,       // movzx eax, di
        0xc3,
    ];
    assert_eq!(encode_x86_64(&f).bytes, expected);
}

#[test]
fn keep_and_when_the_successor_consumes_its_zero_flag() {
    let f = leaf(vec![
        vec![
            mask(PReg::Rdi, PReg::Rdi, 0xff, true),
            MInst::Jmp { target: 1 },
        ],
        vec![
            MInst::SetCc {
                dst: Reg::Phys(PReg::Rax),
                cc: CondCode::E,
            },
            ret(),
        ],
    ]);
    let bytes = encode_x86_64(&f).bytes;
    assert!(
        bytes.starts_with(&[0x81, 0xe7, 0xff, 0, 0, 0]),
        "{bytes:02x?}"
    );
    assert_eq!(eval_machine(&f, &[0x100]).unwrap().0, 1);
    assert_eq!(eval_machine(&f, &[0x101]).unwrap().0, 0);
}

#[test]
fn high_byte_extract_respects_rex_and_live_shift_or_flag_results() {
    use PReg::*;
    let extract = |src, tmp, dst, op, is_32, flags| {
        let shift = MInst::AluRI {
            op,
            dst: Reg::Phys(tmp),
            lhs: Reg::Phys(src),
            imm: 8,
            is_32,
        };
        let mask = mask(dst, tmp, 255, true);
        let mut exit = vec![];
        if flags {
            exit.push(MInst::SetCc {
                cc: CondCode::E,
                dst: Reg::Phys(Rax),
            });
        }
        exit.push(ret());
        let blocks = if flags {
            vec![vec![shift, mask, MInst::Jmp { target: 1 }], exit]
        } else {
            vec![vec![shift, mask, ret()]]
        };
        encode_x86_64(&leaf(blocks)).bytes
    };
    for (src, dst, modrm) in [
        (Rax, Rcx, 0xcc),
        (Rcx, Rdi, 0xfd),
        (Rdx, Rdx, 0xd6),
        (Rbx, Rbp, 0xef),
    ] {
        for (op, is_32) in [(AluOp::Shr, false), (AluOp::Sar, true)] {
            let code = extract(src, dst, dst, op, is_32, false);
            assert_eq!(code, [0x0f, 0xb6, modrm, 0xc3]);
        }
    }
    for (src, tmp, dst, flags) in [
        (Rsi, Rcx, Rcx, false),
        (R9, Rcx, Rcx, false),
        (Rax, R11, R11, false),
        (Rax, Rdx, Rcx, false),
        (Rax, Rcx, Rcx, true),
    ] {
        let code = extract(src, tmp, dst, AluOp::Shr, false, flags);
        // The fallback needs the actual SHR /5, including when the mask's
        // flags reach a consumer in a different block.
        assert!(
            code.windows(3)
                .any(|w| w[0] == 0xc1 && w[1] & 0xf8 == 0xe8 && w[2] == 8),
            "{code:02x?}"
        );
    }
}
