//! Direct x86-64 binary encoder (`MFunc` -> `kfrc_body::EncodedFunction`) and
//! machine-level reference evaluator (`eval_machine`).
//!
//! Organized into 4 focused submodules:
//! - [`frame`]: frame layout analysis (RBP/RSP/realign/shrink-wrap/shared epilogue) + prologue/epilogue
//! - [`flags`]: L32 + L45 inter-block backward EFLAGS liveness fixpoint
//! - [`inst`]: per-instruction `MInst` machine-code emission (`emit_minst`)
//! - `mod.rs`: `EncodeCtx` + 2-pass `rel8` short-branch relaxation driver (`encode_x86_64`)

mod align;
mod flags;
mod frame;
mod inst;

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{CodeRelocation, EncodedFunction};

pub use crate::eval::eval_machine;
use crate::mir::{MFunc, MInst};
use super::encode_gpr::{emit_mov_rr, emit_nop_padding, emit_push};
pub(crate) use super::encode_gpr::phys;

use self::flags::analyze_flow;
use self::frame::FrameLayout;
use self::inst::emit_minst;

pub(self) struct EncodeCtx<'a> {
    pub mfunc: &'a MFunc,
    pub frame: &'a FrameLayout,
    pub bytes: Vec<u8>,
    pub relocations: Vec<CodeRelocation>,
    pub label_offsets: HashMap<u32, usize>,
    pub fixups: Vec<(usize, u32, usize, bool)>,
    /// Macro-fused `(pair_start, pair_end, target_label)` spans for hot-loop `Jcc` instructions
    /// so `align::plan` can prevent 32-byte fetch-window straddles (Wave 7C `x64_fuse_align`).
    pub jcc_spans: Vec<(usize, usize, u32)>,
    pub value_tables: Vec<(usize, u8, std::sync::Arc<[u8]>)>,
    pub jump_tables: Vec<(usize, Vec<u32>)>,
    pub use_long_branch: Vec<bool>,
    pub branch_idx: usize,
    pub rets_seen: usize,
}

/// Encode a register-allocated `MFunc` directly into x86-64 bytes + ELF relocations.
pub fn encode_x86_64(mfunc: &MFunc) -> EncodedFunction {
    let frame = FrameLayout::analyze(mfunc);
    let (block_flags_live, loop_headers) = analyze_flow(mfunc, frame.sw_bb0_insts.as_deref());

    let mut ctx = EncodeCtx {
        mfunc,
        frame: &frame,
        bytes: Vec::with_capacity(mfunc.blocks.len() * 20 + 16),
        relocations: Vec::new(),
        label_offsets: HashMap::default(),
        fixups: Vec::new(),
        jcc_spans: Vec::new(),
        jump_tables: Vec::new(),
        value_tables: Vec::new(),
        use_long_branch: vec![false; frame.branch_count],
        branch_idx: 0,
        rets_seen: 0,
    };

    let mut padding: Option<Vec<u8>> = None;
    let mut align_rounds: u8 = 0;
    const MAX_ALIGN_ROUNDS: u8 = 6;
    loop {
        ctx.bytes.clear();
        ctx.relocations.clear();
        ctx.label_offsets.clear();
        ctx.fixups.clear();
        ctx.jcc_spans.clear();
        ctx.jump_tables.clear();
        ctx.value_tables.clear();
        ctx.branch_idx = 0;
        ctx.rets_seen = 0;

        // --- Compact Prologue (0B leaf, 1B `push cs`/`push rax`, full RBP only when needed!) ---
        if frame.prologue_at_bi.is_none() && frame.exit_frames.is_none() {
            frame.emit_prologue_body(mfunc, &mut ctx.bytes);
        }

        for (bi, block) in mfunc.blocks.iter().enumerate() {
            if let Some(ref pads) = padding {
                emit_nop_padding(&mut ctx.bytes, usize::from(pads[bi]));
            }
            ctx.label_offsets.insert(block.label, ctx.bytes.len());
            if let Some(ref exits) = frame.exit_frames {
                if exits.full == Some(bi) {
                    frame.emit_prologue_body(mfunc, &mut ctx.bytes);
                } else if block.is_diverging {
                    emit_push(&mut ctx.bytes, crate::mir::PReg::Rax);
                }
            } else if frame.prologue_at_bi == Some(bi) {
                frame.emit_prologue_body(mfunc, &mut ctx.bytes);
                if let Some(ref sw) = frame.shrink_wrap {
                    for &(cs, arg) in &sw.sunk_entry_moves {
                        emit_mov_rr(&mut ctx.bytes, cs, arg);
                    }
                }
            }
            let block_insts: &[MInst] = if bi == 0
                && let Some(ref sw_insts) = frame.sw_bb0_insts
            {
                sw_insts
            } else {
                &block.insts
            };
            let flags_live = &block_flags_live[bi];
            let track_jcc = !block.is_cold && block.loop_depth > 0;
            let mut prev_start = ctx.bytes.len();
            let mut prev_fusible = false;
            for (inst_idx, inst) in block_insts.iter().enumerate() {
                let start = ctx.bytes.len();
                emit_minst(&mut ctx, bi, block.is_cold, block_insts, inst_idx, flags_live);
                let end = ctx.bytes.len();
                if track_jcc {
                    if let MInst::Jcc { target, .. } = inst {
                        let pair_start = if prev_fusible { prev_start } else { start };
                        if end > pair_start {
                            ctx.jcc_spans.push((pair_start, end, *target));
                        }
                        prev_fusible = false;
                    } else if end > start {
                        prev_start = start;
                        prev_fusible = matches!(
                            inst,
                            MInst::CmpRR { .. }
                                | MInst::CmpRI { .. }
                                | MInst::CmpRM { .. }
                                | MInst::CmpMI { .. }
                                | MInst::TestRI { .. }
                                | MInst::TestRM { .. }
                                | MInst::TestMI { .. }
                                | MInst::AluRR {
                                    op: crate::mir::AluOp::Add
                                        | crate::mir::AluOp::Sub
                                        | crate::mir::AluOp::And,
                                    ..
                                }
                                | MInst::AluRI {
                                    op: crate::mir::AluOp::Add
                                        | crate::mir::AluOp::Sub
                                        | crate::mir::AluOp::And,
                                    ..
                                }
                        );
                    }
                }
            }
        }

        // Patch branch displacements; if any short `rel8` overflows i8, widen it and re-encode!
        let mut widened = false;
        for &(patch_off, target_lbl, bidx, is_long) in &ctx.fixups {
            let Some(&target_off) = ctx.label_offsets.get(&target_lbl) else {
                panic!(
                    "kfrc-cfg encode: unresolved branch label {target_lbl:#x} in {}",
                    mfunc.symbol
                );
            };
            if is_long {
                let rel = (target_off as isize - (patch_off + 4) as isize) as i32;
                ctx.bytes[patch_off..patch_off + 4].copy_from_slice(&rel.to_le_bytes());
            } else {
                let rel = target_off as isize - (patch_off + 1) as isize;
                if let Ok(rel8) = i8::try_from(rel) {
                    ctx.bytes[patch_off] = rel8 as u8;
                } else {
                    ctx.use_long_branch[bidx] = true;
                    widened = true;
                }
            }
        }
        if widened {
            // Alignment padding caused one or more tight `rel8` branches to widen to `rel32`.
            // Clear stale padding so the next settled pass computes exact alignment for the
            // newly widened branch lengths (monotone in `use_long_branch`, bounded by `MAX_ALIGN_ROUNDS`).
            padding = None;
            continue;
        }
        if !widened {
            // Final instruction lengths are known. Align hot loop headers reliably, allowing
            // tight crossing `rel8` branches to relax to `rel32` instead of silently dropping
            // alignment to 0 bytes when unrelated upstream sizes shift.
            if padding.is_none()
                && frame.max_loop_depth > 0
                && !kfrc_cfg_ir::PassEnv::get().is_disabled("align_loops")
            {
                let respect_slack = align_rounds >= MAX_ALIGN_ROUNDS;
                align_rounds = align_rounds.saturating_add(1);
                if let Some(pads) = align::plan(&ctx, loop_headers.as_deref(), fn_align() as usize, respect_slack) {
                    padding = Some(pads);
                    continue;
                }
            }
            for (patch, align, data) in &ctx.value_tables {
                ctx.bytes.resize(ctx.bytes.len().next_multiple_of(usize::from(*align)), 0);
                let delta = i32::try_from(ctx.bytes.len() - (*patch + 4)).expect("value table exceeds rel32");
                ctx.bytes[*patch..*patch+4].copy_from_slice(&delta.to_le_bytes());
                ctx.bytes.extend_from_slice(data);
            }
            // Emit inline 4-byte-aligned PC-relative jump tables at the tail of `.text` (0 relocs!).
            for (lea_patch, targets) in &ctx.jump_tables {
                while (ctx.bytes.len() & 3) != 0 {
                    ctx.bytes.push(0x90);
                }
                let jt_off = ctx.bytes.len();
                let lea_rel = (jt_off as isize - (*lea_patch + 4) as isize) as i32;
                ctx.bytes[*lea_patch..*lea_patch + 4].copy_from_slice(&lea_rel.to_le_bytes());
                for &target_lbl in targets {
                    let Some(&target_off) = ctx.label_offsets.get(&target_lbl) else {
                        panic!(
                            "kfrc-cfg encode: unresolved jump table label {target_lbl:#x} in {}",
                            mfunc.symbol
                        );
                    };
                    let rel = (target_off as isize - jt_off as isize) as i32;
                    ctx.bytes.extend_from_slice(&rel.to_le_bytes());
                }
            }
            break;
        }
    }

    let has_simd128 = mfunc.blocks.iter().any(|b| {
        b.insts.iter().any(|i| {
            matches!(
                i,
                MInst::Simd128Xmm { .. } | MInst::LoadXmm128 { .. } | MInst::LoadXmmInt { .. } | MInst::StoreXmm128 { .. }
            )
        })
    });
    let align = if mfunc.section_tier == kfrc_body::CodeSectionTier::Hot || frame.uses_wide_vec || has_simd128 {
        kfrc_cfg_ir::PassEnv::get().hot_simd_align
    } else if mfunc.blocks.first().is_some_and(|b| b.is_cold) {
        1
    } else if frame.max_loop_depth > 0 {
        fn_align()
    } else if ctx.bytes.len() <= 32 {
        4
    } else {
        fn_align().min(16)
    };
    EncodedFunction {
        symbol: mfunc.symbol.clone(),
        bytes: ctx.bytes,
        align,
        relocations: ctx.relocations,
        section_tier: mfunc.section_tier,
    }
}

/// Configurable universal function alignment (from `PassEnv::fn_align`, default `32`).
#[inline]
fn fn_align() -> u64 {
    kfrc_cfg_ir::PassEnv::get().fn_align
}
